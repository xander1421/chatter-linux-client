use super::*;

impl LinkDeviceService {
    /// Start a provisioning session as a new device.
    ///
    /// Generates the ephemeral X25519 keypair locally, calls the server,
    /// builds the QR URL. The returned session must be kept in memory until
    /// the envelope arrives — its private key cannot be persisted safely
    /// without compromising secrecy.
    pub async fn start_as_new_device(
        &self,
        device_info: &str,
        device_name: &str,
    ) -> Result<NewDeviceSession, LinkDeviceError> {
        let ephemeral = ProvisioningKeypair::generate();
        let psk = crate::crypto::provisioning::generate_psk()?;
        let pub_b64 = base64_url(&ephemeral.public_bytes());
        let psk_b64 = Zeroizing::new(base64_url(psk.as_ref()));

        let mut client = self.provisioning_client()?;
        let response = client.start_provisioning(device_info).await?;

        let server_url = self.grpc_pool.endpoint();
        let qr_url = build_link_url(
            &response.provisioning_uuid,
            &pub_b64,
            &psk_b64,
            Some(&server_url),
            Some(device_name),
        );

        Ok(NewDeviceSession {
            uuid: response.provisioning_uuid,
            qr_url,
            expires_at: response.expires_at,
            ephemeral,
            psk,
            device_info: device_info.to_string(),
            device_name: device_name.to_string(),
        })
    }

    /// Poll until the primary uploads the envelope.
    ///
    /// Returns the decrypted [`ProvisionMessage`] on success. Caller is then
    /// responsible for [`complete_linking`] to finalize the device on the
    /// server.
    pub async fn poll_until_envelope(
        &self,
        session: &NewDeviceSession,
    ) -> Result<ProvisionMessage, LinkDeviceError> {
        let mut delay = Duration::from_secs(1);
        let deadline = std::time::SystemTime::UNIX_EPOCH
            + Duration::from_nanos(session.expires_at)
            + Duration::from_secs(5);
        loop {
            if std::time::SystemTime::now() > deadline {
                return Err(LinkDeviceError::SessionEnded(
                    "Provisioning session expired".into(),
                ));
            }
            // Recreate the lazy RPC handle each time: transport changes retire
            // old channels, and a backgrounded mobile app may resume on a new route.
            let mut client = match self.provisioning_client() {
                Ok(client) => client,
                Err(LinkDeviceError::Network(error)) if retryable_provisioning_error(&error) => {
                    if error.is_transport_error()
                        || matches!(error, NetworkError::ConnectionFailed(_))
                    {
                        self.grpc_pool.disconnect();
                    }
                    let _ = self.grpc_pool.channel();
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let result = match client.poll_provisioning_message(&session.uuid).await {
                Ok(result) => {
                    delay = Duration::from_secs(1);
                    result
                }
                Err(error) if retryable_provisioning_error(&error) => {
                    if error.is_transport_error()
                        || matches!(error, NetworkError::ConnectionFailed(_))
                    {
                        self.grpc_pool.disconnect();
                        let _ = self.grpc_pool.channel();
                    }
                    tracing::info!(error = %error, "provisioning poll will reconnect and retry");
                    let remaining = deadline
                        .duration_since(std::time::SystemTime::now())
                        .unwrap_or_default();
                    if remaining.is_zero() {
                        return Err(LinkDeviceError::SessionEnded(
                            "Provisioning session expired".into(),
                        ));
                    }
                    tokio::time::sleep(delay.min(remaining)).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            match result {
                ProvisioningPollResult::Envelope(env) => {
                    return decrypt_envelope(&session.ephemeral, &session.psk, &env)
                        .map_err(LinkDeviceError::Crypto);
                }
                ProvisioningPollResult::Pending { retry_after_ms } => {
                    let delay = Duration::from_millis(retry_after_ms.clamp(1_000, 5_000) as u64);
                    let remaining = deadline
                        .duration_since(std::time::SystemTime::now())
                        .unwrap_or_default();
                    if remaining.is_zero() {
                        return Err(LinkDeviceError::SessionEnded(
                            "Provisioning session expired".into(),
                        ));
                    }
                    tokio::time::sleep(delay.min(remaining)).await;
                }
                ProvisioningPollResult::Expired { message }
                | ProvisioningPollResult::Cancelled { message } => {
                    return Err(LinkDeviceError::SessionEnded(message));
                }
            }
        }
    }

    /// Complete the link using the decrypted [`ProvisionMessage`] and an
    /// already-generated prekey bundle.
    ///
    /// On success this:
    /// 1. Imports the primary's identity keypair into the local key store.
    /// 2. Persists current_user_id, device_id, profile key, auth token.
    /// 3. Configures the auth interceptor for Basic auth.
    ///
    /// The caller is responsible for: generating the prekey bundle (use
    /// [`PreKeyManager`] against a fresh registration ID), kicking off
    /// background services, and routing the UI to the main view.
    pub async fn complete_linking(
        &self,
        session: NewDeviceSession,
        provision: ProvisionMessage,
    ) -> Result<CompletedLink, LinkDeviceError> {
        if provision.aci_identity_key_private.len() != 32 {
            return Err(LinkDeviceError::Invalid(
                "ProvisionMessage.aci_identity_key_private must be 32 bytes".into(),
            ));
        }
        if provision.profile_key.len() != 32 {
            return Err(LinkDeviceError::Invalid(
                "ProvisionMessage.profile_key must be 32 bytes".into(),
            ));
        }
        if provision.aci.is_empty() {
            return Err(LinkDeviceError::Invalid(
                "ProvisionMessage.aci is required".into(),
            ));
        }
        // Without the salt this device can never derive the PIN's SVR secret
        // (check the PIN, rewrite the backup); without the handle it shows none.
        if provision.svr_salt_username.is_empty() || provision.full_username.is_empty() {
            return Err(LinkDeviceError::Invalid(
                "ProvisionMessage.svr_salt_username and full_username are required".into(),
            ));
        }
        if !provision.master_key.is_empty() && provision.master_key.len() != 32 {
            return Err(LinkDeviceError::Invalid(
                "ProvisionMessage.master_key (PIN fingerprint) must be 32 bytes when present"
                    .into(),
            ));
        }

        let user_id: crate::domain::ids::UserId = provision
            .aci
            .parse()
            .map_err(|e| LinkDeviceError::Invalid(format!("invalid aci: {e}")))?;

        if self
            .settings_repo
            .get_bytes(keys::DEVICE_AUTH_TOKEN)?
            .is_some()
        {
            return Err(LinkDeviceError::Invalid(
                "sign out before linking a device".into(),
            ));
        }
        use crate::services::auth_service::{
            cache_saved_messages_channel, restore_staged_attachments, unlinked_account,
            wipe_switched_account, wipe_unlinked_install,
        };
        let local_owner = crate::storage::unlink::local_account_owner(&self.database)?;
        let switching = local_owner != Some(user_id);
        let replacing_history = unlinked_account(&self.settings_repo).is_some();

        // Reconstruct identity keypair from primary's private key.
        let priv_bytes = Zeroizing::new(provision.aci_identity_key_private.clone());
        let private = PrivateKey::deserialize(priv_bytes.as_slice())
            .map_err(|e| CryptoError::Protocol(format!("identity priv parse: {e}")))?;
        let public = private
            .public_key()
            .map_err(|e| CryptoError::Protocol(format!("derive identity pub: {e}")))?;
        let identity_key = IdentityKey::new(public);
        let identity_pair = IdentityKeyPair::new(identity_key, private);

        let identity_pair_serialized = identity_pair.serialize();
        if !switching
            && !replacing_history
            && let Some((_, existing_pair)) =
                IdentityKeyManager::new(self.key_store.clone()).get_identity()?
            && existing_pair.serialize().as_ref() != identity_pair_serialized.as_ref()
        {
            return Err(LinkDeviceError::Invalid(
                "the provisioning identity differs from the local account identity".into(),
            ));
        }

        // Stage fresh prekeys in memory. Until provisioning is authenticated,
        // neither another account's data nor its prekeys may be overwritten.
        let (registration_id, signed, kyber, one_time, kyber_one_time) = {
            use libsignal_protocol::{
                KeyPair, KyberPreKeyId, KyberPreKeyRecord, PreKeyId, PreKeyRecord, kem,
            };
            let mut rng = rand::rngs::OsRng.unwrap_err();
            let reg_id = (rand::Rng::random::<u32>(&mut rng) % 0x3fff) + 1;
            let signed = PreKeyManager::new_signed_prekey(&mut rng, 1, &identity_pair)?;
            let kyber_key = |id| {
                KyberPreKeyRecord::generate(
                    kem::KeyType::Kyber1024,
                    KyberPreKeyId::from(id),
                    identity_pair.private_key(),
                )
                .map_err(|error| CryptoError::Protocol(error.to_string()))
            };
            let kyber = kyber_key(1u32)?;
            let one_time = (1..=100u32)
                .map(|id| PreKeyRecord::new(PreKeyId::from(id), &KeyPair::generate(&mut rng)))
                .collect::<Vec<_>>();
            let kyber_one_time = (2..=101u32).map(kyber_key).collect::<Result<Vec<_>, _>>()?;
            (reg_id, signed, kyber, one_time, kyber_one_time)
        };

        // Profile key + auth token (server-side token is bootstrapped via
        // device_credentials::generate; the server also expects it in
        // CompleteDeviceLinkingRequest, supplied below).
        let mut profile_key = Zeroizing::new([0u8; 32]);
        profile_key.copy_from_slice(&provision.profile_key);
        let credentials = DeviceCredentials::generate(/* placeholder */ 1, &profile_key);
        let device_auth_token = credentials.auth_token().as_bytes();

        use chatter_proto::chat_v1::SignalPreKeyBundle;
        use chatter_proto::chat_v1::signal_pre_key_bundle::{
            KyberPreKeyRecord as ProtoKyberPreKey, PreKeyRecord as ProtoPreKey,
            SignedPreKeyRecord as ProtoSignedPreKey,
        };
        use libsignal_protocol::GenericSignedPreKey;

        let signed_id: u32 = signed
            .id()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
            .into();
        let signed_pub = signed
            .public_key()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
            .serialize()
            .to_vec();
        let signed_sig = signed
            .signature()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        // Chatter-owned wire field is NANOSECONDS; libsignal stores millis.
        // The server reads this with time.Unix(0, ts), so sending millis dated
        // the linked device's signed prekey to 1970-01-01T00:29:44Z — ~56 years
        // "old". Registration already converts (see auth_service.rs); this path
        // did not, so every linked bundle was stored pre-aged and would be
        // treated as long expired by any age check.
        let signed_ts = signed
            .timestamp()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
            .epoch_millis()
            * 1_000_000;

        let kyber_id: u32 = kyber
            .id()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
            .into();
        let kyber_pub = kyber
            .public_key()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
            .serialize()
            .to_vec();
        let kyber_sig = kyber
            .signature()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;

        let identity_pub_full = identity_pair.identity_key().serialize().to_vec();

        let one_time_first = if let Some(pk) = one_time.first() {
            let id: u32 = pk
                .id()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .into();
            let pub_bytes = pk
                .public_key()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .serialize()
                .to_vec();
            Some(ProtoPreKey {
                id,
                public_key: pub_bytes,
            })
        } else {
            None
        };

        let prekey_bundle = SignalPreKeyBundle {
            identity_key: identity_pub_full.clone(),
            registration_id,
            // Placeholder. The server assigns the real device_id in
            // CreateLinkedDevice (MAX(device_id)+1) and ignores this field
            // entirely — the new device cannot know its id before the server
            // allocates it. This said 0, but the shared SignalPreKeyBundle
            // contract requires device_id >= 1 (common.proto:167, correct for
            // every other use of the message: a real device is never 0), so
            // the server rejected every CompleteDeviceLinking with
            // "prekey_bundle.device_id: must be greater than or equal to 1"
            // and linking could never complete. 1 matches the placeholder
            // already used for DeviceCredentials::generate above.
            device_id: 1,
            signed_prekey: Some(ProtoSignedPreKey {
                id: signed_id,
                public_key: signed_pub,
                signature: signed_sig,
                timestamp: signed_ts,
            }),
            one_time_prekey: one_time_first,
            kyber_prekey: Some(ProtoKyberPreKey {
                id: kyber_id,
                public_key: kyber_pub,
                signature: kyber_sig,
                // Nanoseconds, as above — this field had the same millis bug.
                timestamp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or_default(),
            }),
            unrestricted_unidentified_access: Some(false),
        };

        let mut initial_one_time: Vec<ProtoPreKey> = Vec::new();
        for pk in one_time.iter().skip(1) {
            let id: u32 = pk
                .id()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .into();
            let pub_bytes = pk
                .public_key()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .serialize()
                .to_vec();
            initial_one_time.push(ProtoPreKey {
                id,
                public_key: pub_bytes,
            });
        }

        // Build the PQOPK batch for the server. Unlike the classical OPK, every
        // PQ prekey carries an XEdDSA signature over its public key (PQXDH §3.2);
        // the server rejects the batch outright if it does not verify. None are
        // held back for the bundle: the bundle's `kyber_prekey` field is the
        // last-resort PQSPK, and the server picks a PQOPK from this pool at
        // handout time.
        let mut initial_kyber_one_time: Vec<ProtoKyberPreKey> = Vec::new();
        for kpk in &kyber_one_time {
            let id: u32 = kpk
                .id()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .into();
            let public = kpk
                .public_key()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .serialize()
                .to_vec();
            let sig = kpk
                .signature()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?;
            // Chatter-owned wire field is nanoseconds; libsignal stores millis.
            let ts = kpk
                .timestamp()
                .map_err(|e| CryptoError::Protocol(e.to_string()))?
                .epoch_millis()
                * 1_000_000;
            initial_kyber_one_time.push(ProtoKyberPreKey {
                id,
                public_key: public,
                signature: sig,
                timestamp: ts,
            });
        }

        // Encrypted to the account profile key + identity key we were just
        // handed, so only the account's own devices can read it.
        let encrypted_name = crate::crypto::device_name::encrypt_device_name(
            &session.device_name,
            &profile_key,
            &identity_pair,
        )?;

        let mut completion = None;
        for attempt in 0..2 {
            let mut client =
                ProvisioningClient::new(self.grpc_pool.channel(), self.grpc_pool.auth_clone());
            match client
                .complete_device_linking(
                    &provision.provisioning_code,
                    device_auth_token,
                    &session.device_info,
                    encrypted_name.clone(),
                    prekey_bundle.clone(),
                    initial_one_time.clone(),
                )
                .await
            {
                Ok(response) => {
                    completion = Some(response);
                    break;
                }
                Err(error) if error.is_provably_unsent() && attempt == 0 => {
                    self.grpc_pool.disconnect();
                    let _ = self.grpc_pool.channel();
                }
                Err(error) => return Err(error.into()),
            }
        }
        let response = completion.ok_or_else(|| {
            LinkDeviceError::Network(NetworkError::RequestNotSent(
                "completion request not sent".into(),
            ))
        })?;

        let device_id = response.device_id;

        // Prove the provisioned owner with the freshly issued credential
        // before changing local data. The link response may omit the profile.
        let linked_credentials = DeviceCredentials::from_stored(
            device_id,
            *device_auth_token,
            *credentials.unidentified_access_key(),
        );
        let linked_auth = AuthInterceptor::new();
        linked_auth.set_basic(
            linked_credentials.auth_username(&user_id.to_string()),
            linked_credentials.auth_token_base64(),
        );
        let mut linked_client = AuthClient::new(self.grpc_pool.channel(), linked_auth.clone());
        let mut linked_identity = Err(NetworkError::Unknown("identity lookup did not run".into()));
        for attempt in 0..3 {
            linked_client = AuthClient::new(self.grpc_pool.channel(), linked_auth.clone());
            linked_identity = linked_client.get_my_identity().await;
            match &linked_identity {
                Ok(_) => break,
                Err(error) if retryable_provisioning_error(error) && attempt < 2 => {
                    if error.is_transport_error()
                        || matches!(error, NetworkError::ConnectionFailed(_))
                    {
                        self.grpc_pool.disconnect();
                        let _ = self.grpc_pool.channel();
                    }
                    tokio::time::sleep(Duration::from_millis(250 * (attempt + 1) as u64)).await;
                }
                Err(_) => break,
            }
        }

        // The server sends our display name encrypted with the provisioned
        // profile key. Decrypt before the local commit so its write is covered
        // by the same server cleanup on failure.
        let display_name = response
            .user_profile
            .as_ref()
            .map(|p| p.display_name.clone())
            .filter(|s| !s.is_empty())
            .and_then(|encrypted_b64| {
                use base64::Engine;
                let pk: [u8; 32] = profile_key[..].try_into().ok()?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&encrypted_b64)
                    .ok()?;
                crate::crypto::profile_crypto::decrypt_display_name(&pk, &bytes)
                    .ok()
                    .filter(|n| !n.is_empty())
            });

        let local_commit = async {
            let linked_identity = linked_identity?;
            if linked_identity.user_id.parse().ok() != Some(user_id)
                || linked_identity.device_id != device_id
            {
                return Err(LinkDeviceError::Invalid(
                    "link returned a different account or device".into(),
                ));
            }
            if switching {
                self.grpc_pool.auth_clone().clear();
                let wipe = || wipe_switched_account(&self.database, |_| Ok(()));
                #[cfg(feature = "mesh")]
                if let Some(mesh) = &self.mesh {
                    mesh.wipe_for_account_switch(wipe).await?;
                } else {
                    wipe()?;
                }
                #[cfg(not(feature = "mesh"))]
                wipe()?;
            } else if replacing_history {
                wipe_unlinked_install(&self.database)?;
            } else {
                restore_staged_attachments(&self.database)?;
            }

            let protocol = |error: libsignal_protocol::SignalProtocolError| {
                CryptoError::Protocol(error.to_string())
            };
            self.key_store
                .save_signed_prekey(signed_id, &signed.serialize().map_err(protocol)?)?;
            self.key_store
                .save_kyber_prekey(kyber_id, &kyber.serialize().map_err(protocol)?)?;
            for key in one_time {
                self.key_store.save_prekey(
                    key.id().map_err(protocol)?.into(),
                    &key.serialize().map_err(protocol)?,
                )?;
            }
            for key in kyber_one_time {
                self.key_store.save_kyber_prekey(
                    key.id().map_err(protocol)?.into(),
                    &key.serialize().map_err(protocol)?,
                )?;
            }
            if self.key_store.has_local_identity()? {
                self.key_store
                    .update_local_registration_id(registration_id)?;
            } else {
                self.key_store
                    .set_local_identity(registration_id, &identity_pair_serialized)?;
            }

            cache_saved_messages_channel(&self.settings_repo, user_id)?;
            self.settings_repo
                .set_string(keys::CURRENT_USER_ID, &user_id.to_string())?;
            self.settings_repo
                .set(keys::CURRENT_DEVICE_ID, &device_id)?;
            self.settings_repo
                .set_bytes(keys::PROFILE_KEY, profile_key.as_slice())?;
            self.settings_repo
                .set_bytes(keys::DEVICE_AUTH_TOKEN, device_auth_token)?;
            self.settings_repo
                .set_bytes(keys::IDENTITY_KEY_PUBLIC, &identity_pub_full)?;
            self.settings_repo
                .set_string(keys::SVR_SALT_USERNAME, &provision.svr_salt_username)?;
            self.settings_repo
                .set_string(keys::FULL_USERNAME, &provision.full_username)?;
            adopt_provisioned_pin_fingerprint(&self.settings_repo, &provision)?;
            adopt_provisioned_settings(&self.settings_repo, &user_id, &provision)?;
            if let Some(ref name) = display_name {
                self.settings_repo.set_string(keys::DISPLAY_NAME, name)?;
            }
            crate::services::signal::kt_anchor::authorize_linked_owner_identity(
                &self.settings_repo,
                &user_id.to_string(),
                &identity_pub_full,
            )?;
            Ok::<(), LinkDeviceError>(())
        }
        .await;

        if let Err(original_error) = local_commit {
            // Logout of the newly authenticated device retires its server row,
            // prekeys and queued messages. Use a private interceptor so a
            // failed local commit never authenticates the app as this device.
            match linked_client.logout(device_id, None).await {
                Ok(()) => {
                    tracing::info!(device_id, "Retired linked device after local commit failed")
                }
                Err(_) => tracing::error!(
                    device_id,
                    "Could not retire linked device after local commit failed"
                ),
            }
            return Err(original_error);
        }

        // Configure auth interceptor for Basic auth.
        //
        // Rebind the credentials to the device_id the SERVER just assigned.
        // `credentials` above was built with a placeholder of 1 because this
        // device cannot know its own id until CompleteDeviceLinking returns, and
        // auth_username() formats `{user_id}.{device_id}` — so authenticating
        // with the placeholder claims to be device 1, the PRIMARY. The server
        // verifies the token against (user_id, device_id), and this device's
        // token is registered under its real id, so every authenticated request
        // from a linked device was rejected. The auth token and UAK are
        // unchanged; only the id they are presented under is corrected.
        let credentials = DeviceCredentials::from_stored(
            device_id,
            *credentials.auth_token().as_bytes(),
            *credentials.unidentified_access_key(),
        );
        self.grpc_pool.auth().set_basic(
            credentials.auth_username(&user_id.to_string()),
            credentials.auth_token_base64(),
        );

        // Seed this device's PQOPK pool on the server. Reuses the existing
        // RefreshPreKeys RPC rather than adding a field to
        // CompleteDeviceLinking, which also satisfies both ordering
        // constraints for free:
        //   - signal_kyber_one_time_prekeys has an FK on
        //     signal_prekey_bundles(user_id, device_id), so this device's
        //     bundle must already exist — i.e. after complete_device_linking.
        //   - RefreshPreKeys is authenticated, so this must follow set_basic
        //     directly above.
        // The classical OPKs rode along inside CompleteDeviceLinkingRequest and
        // are already uploaded by this point; only the PQ pool is sent here.
        // This is the same shape as the registration-side seeding in
        // `services/auth_service.rs::register`.
        //
        // A failure here is logged, not fatal: the device is already linked
        // server-side, and PQXDH still succeeds against the last-resort PQSPK
        // (spec-permitted). Failing the link outright — after the identity and
        // auth state above are committed — would strand a half-linked device,
        // a worse outcome than the degradation it avoids. The background
        // replenisher refills both pools together on its next pass.
        if !initial_kyber_one_time.is_empty() {
            let pq_count = initial_kyber_one_time.len();
            let mut seeded = false;
            for attempt in 0..3 {
                let mut auth_client = self.grpc_pool.auth_client();
                match auth_client
                    .refresh_pre_keys_with_kyber_otpk(Vec::new(), initial_kyber_one_time.clone())
                    .await
                {
                    Ok(()) => {
                        seeded = true;
                        break;
                    }
                    Err(error) if retryable_provisioning_error(&error) && attempt < 2 => {
                        if error.is_transport_error()
                            || matches!(error, NetworkError::ConnectionFailed(_))
                        {
                            self.grpc_pool.disconnect();
                            let _ = self.grpc_pool.channel();
                        }
                        tokio::time::sleep(Duration::from_millis(250 * (attempt + 1) as u64)).await;
                    }
                    Err(e) => {
                        tracing::error!(device_id, error = %e, "Failed to seed PQOPK pool for linked device — PQXDH will fall back to the last-resort PQSPK until the replenisher runs");
                        break;
                    }
                }
            }
            if seeded {
                tracing::info!(
                    device_id,
                    pq_opk = pq_count,
                    "Seeded PQOPK pool for linked device"
                );
            } else {
                tracing::error!(
                    device_id,
                    "Failed to seed PQOPK pool for linked device after retries — PQXDH will fall back to the last-resort PQSPK until the replenisher runs"
                );
            }
        }

        // Link'n'Sync import (§30): if the primary exported a transfer archive,
        // fetch it, decrypt with the ephemeral-key-derived KEK, and import the
        // message history + social graph. Best-effort, exactly like the PQOPK
        // seed above: the device is already linked, so a poll/decrypt failure
        // leaves it linked-without-history, never stranded. Absent key = the
        // primary offered no history, which is a legal link.
        if let Some(eph) = provision.ephemeral_backup_key.as_deref() {
            if eph.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(eph);
                self.import_transfer_archive(
                    &session.uuid,
                    &key,
                    &provision.aci,
                    provision.primary_device_registration_id,
                )
                .await;
                key.zeroize();
            } else {
                tracing::warn!(
                    "provision ephemeral_backup_key is not 32 bytes; linking without history"
                );
            }
        }

        Ok(CompletedLink {
            user_id,
            device_id,
            display_name,
        })
    }
}

pub(super) fn retryable_provisioning_error(error: &NetworkError) -> bool {
    matches!(
        error,
        NetworkError::Timeout
            | NetworkError::ConnectionFailed(_)
            | NetworkError::Unavailable
            | NetworkError::TransportChanged
            | NetworkError::RateLimited
            | NetworkError::Unknown(_)
            | NetworkError::RequestNotSent(_)
            | NetworkError::ServerError(_)
    )
}

/// Drive the full new-device flow: start → render QR → poll → complete.
/// Emits progress on `tx`. Terminal event is always `Linked`, `Failed`, or
/// `Cancelled`. Cleans up `active_uuid` before returning regardless.
pub(super) async fn run_flow(
    svc: Arc<LinkDeviceService>,
    device_info: String,
    device_name: String,
    tx: mpsc::UnboundedSender<LinkProgress>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
) {
    // 1. Start session + render QR.
    let session = match svc.start_as_new_device(&device_info, &device_name).await {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(LinkProgress::Failed(format!("start failed: {e}")));
            return;
        }
    };
    let uuid = session.uuid.clone();
    let url = session.qr_url.clone();
    let expires_at = session.expires_at;

    let qr_png = match qr_png_for_link_url(&url, 512) {
        Ok(p) => p,
        Err(e) => {
            let _ = tx.send(LinkProgress::Failed(format!("QR render: {e}")));
            return;
        }
    };

    *svc.active_uuid.lock() = Some(uuid.clone());

    let _ = tx.send(LinkProgress::QrReady {
        url,
        qr_png,
        expires_at,
        verification_code: verification_code_for_pub(&session.ephemeral.public_bytes()),
    });
    let _ = tx.send(LinkProgress::WaitingForApproval);

    // 2. Poll for envelope.
    let provision = match svc.poll_until_envelope(&session).await {
        Ok(p) => p,
        Err(LinkDeviceError::SessionEnded(msg)) => {
            *svc.active_uuid.lock() = None;
            let _ = tx.send(LinkProgress::Cancelled);
            tracing::info!(reason = %msg, "Provisioning session ended");
            return;
        }
        Err(e) => {
            *svc.active_uuid.lock() = None;
            let _ = tx.send(LinkProgress::Failed(format!("poll failed: {e}")));
            return;
        }
    };

    *svc.active_uuid.lock() = None;
    let _ = tx.send(LinkProgress::Approved);

    // Serialize the server completion and local account change with sign-in.
    let _lifecycle = lifecycle.lock().await;
    match svc.complete_linking(session, provision).await {
        Ok(c) => {
            let _ = tx.send(LinkProgress::Linked(c));
        }
        Err(e) => {
            let _ = tx.send(LinkProgress::Failed(format!("complete failed: {e}")));
        }
    }
}

/// Adopt the primary's one-way local PIN fingerprint (32 bytes, carried inside
/// the E2E `ProvisionMessage.master_key` slot) so the linked device can verify
/// the PIN locally for `retry_svr_backup` and missing-backup PIN changes.
/// Empty when linking from an older primary; ignored cleanly.
pub(super) fn adopt_provisioned_pin_fingerprint(
    settings: &SettingsRepository,
    provision: &ProvisionMessage,
) -> Result<(), StorageError> {
    if provision.master_key.len() == 32 {
        settings.set_bytes(keys::PIN_FINGERPRINT, &provision.master_key)?;
    }
    Ok(())
}

/// Adopt the primary's privacy settings a [`ProvisionMessage`] carries, as
/// from a `ConfigurationSync` of our own: call once `user_id` is stored as the
/// current user.
pub(super) fn adopt_provisioned_settings(
    settings: &SettingsRepository,
    user_id: &crate::domain::ids::UserId,
    provision: &ProvisionMessage,
) -> Result<(), StorageError> {
    crate::services::configuration_sync::apply(
        settings,
        user_id,
        &chatter_proto::content_v1::ConfigurationSync {
            read_receipts: provision.read_receipts,
            typing_indicators: provision.typing_indicators,
            delivery_receipts: provision.delivery_receipts,
        },
    )?;
    Ok(())
}
