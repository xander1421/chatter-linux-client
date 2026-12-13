use std::time::SystemTime;

use libsignal_protocol::{
    CiphertextMessageType, IdentityKeyStore, ProtocolAddress, SessionStore, SignalProtocolError,
    message_encrypt, sealed_sender_encrypt, sealed_sender_encrypt_from_usmc,
};
// SECURITY: each ephemeral-key draw must hit the OS directly so a process
// memory disclosure cannot rewind the RNG.
//
// In rand 0.9, `OsRng` implements only `TryRngCore + TryCryptoRng` (its
// syscalls are fallible). libsignal-protocol wants the infallible
// `RngCore + CryptoRng` traits. `OsRng.unwrap_err()` returns an
// `UnwrapErr<OsRng>` adapter that satisfies both - each draw still goes to
// the OS getrandom() syscall; on the (effectively impossible on Linux post-
// boot) failure path it panics rather than silently producing weak output.
//
// We deliberately do NOT use `StdRng::from_os_rng()` here: that seeds a
// userspace ChaCha PRG once and then every draw within the call comes from
// that single seed - a process memory disclosure recovers the seed and
// reproduces every ephemeral key.
use rand::TryRngCore;
use rand::rngs::OsRng;

use crate::error::CryptoError;

use super::{
    ContentHint, MAX_SEALED_BODY_BYTES, SealedBatchShape, SealedSenderManager, SenderCertificate,
    UnidentifiedSenderMessageContent, validate_sealed_body_size,
};

fn encryption_error(error: SignalProtocolError) -> CryptoError {
    crate::crypto::signal::outbound_identity_error(&error)
        .unwrap_or_else(|| CryptoError::EncryptionFailed(error.to_string()))
}

/// Pad inside the authenticated encryption. The protobuf decoder skips
/// this unknown USMC field, while libsignal seals the full serialized bytes.
async fn seal_padded_usmc(
    message_type: CiphertextMessageType,
    contents: Vec<u8>,
    sender_cert: &SenderCertificate,
    destination: &ProtocolAddress,
    group_id: Option<&[u8]>,
    identities: &impl IdentityKeyStore,
    size: usize,
) -> Result<Vec<u8>, CryptoError> {
    let usmc = UnidentifiedSenderMessageContent::new(
        message_type,
        sender_cert.clone(),
        contents,
        ContentHint::Default,
        group_id.map(<[u8]>::to_vec),
    )
    .map_err(encryption_error)?;
    let padded = SealedSenderManager::pad_usmc(&usmc, size)?;
    SealedSenderManager::encrypt_from_content(&padded, destination, identities).await
}

impl SealedSenderManager {
    pub(crate) fn pad_usmc(
        usmc: &UnidentifiedSenderMessageContent,
        size: usize,
    ) -> Result<UnidentifiedSenderMessageContent, CryptoError> {
        use prost::encoding::{WireType, encode_key, encode_varint, encoded_len_varint, key_len};
        const PADDING_FIELD: u32 = 15;
        let mut bytes = usmc.serialized().map_err(encryption_error)?.to_vec();
        if bytes.len() != size {
            let fit = |len: usize| {
                (1..=3).find_map(|len_bytes| {
                    let n = size.checked_sub(len + key_len(PADDING_FIELD) + len_bytes)?;
                    (encoded_len_varint(n as u64) == len_bytes).then_some(n)
                })
            };
            if fit(bytes.len()).is_none() {
                // One empty field covers gaps at protobuf varint boundaries.
                encode_key(PADDING_FIELD, WireType::LengthDelimited, &mut bytes);
                encode_varint(0, &mut bytes);
            }
            let padding = fit(bytes.len()).ok_or_else(|| {
                CryptoError::EncryptionFailed("Sealed content does not fit fixed envelope".into())
            })?;
            encode_key(PADDING_FIELD, WireType::LengthDelimited, &mut bytes);
            encode_varint(padding as u64, &mut bytes);
            bytes.resize(size, 0);
        }
        UnidentifiedSenderMessageContent::deserialize(&bytes).map_err(encryption_error)
    }

    /// Encrypt against an in-memory write overlay, then admit ALL envelopes
    /// before persisting any ratchet state. Return these exact ciphertexts:
    /// never probe-and-re-encrypt, estimate Kyber/SPQR overhead or classify a
    /// server error as safe. The actor serializes preparation and commit.
    pub(crate) async fn encrypt_bounded_batch(
        plaintext: &[u8],
        sender_cert: &SenderCertificate,
        destinations: &[ProtocolAddress],
        group_id: Option<&[u8]>,
        shape: SealedBatchShape,
        base: &crate::crypto::SignalStore,
        permit: &crate::services::gateway::submission::SubmissionPermit,
    ) -> Result<Vec<(ProtocolAddress, Vec<u8>, u32)>, crate::error::ServiceError> {
        let mut staged = super::super::store::StagedSignalStore::new(base.clone());
        let mut identities = staged.clone();
        let mut envelopes = Vec::with_capacity(destinations.len());
        let mut blocked = None;
        let mut seen = std::collections::HashSet::new();
        for destination in destinations {
            if !seen.insert(destination) {
                return Err(crate::error::ServiceError::Validation(
                    "duplicate sealed destination".into(),
                ));
            }
            if let Some(size) = shape.padded_usmc_size() {
                if destination.name() == sender_cert.sender_uuid().map_err(encryption_error)?
                    && destination.device_id()
                        == sender_cert.sender_device_id().map_err(encryption_error)?
                {
                    // Our device drops this echo as soon as it authenticates
                    // the certificate. It needs no pairwise session with itself.
                    let ciphertext = seal_padded_usmc(
                        CiphertextMessageType::Whisper,
                        Vec::new(),
                        sender_cert,
                        destination,
                        group_id,
                        &identities,
                        size,
                    )
                    .await?;
                    validate_sealed_body_size(ciphertext.len(), MAX_SEALED_BODY_BYTES)?;
                    let SealedBatchShape::PrivateChannelKey {
                        echo_registration: Some(registration_id),
                    } = shape
                    else {
                        return Err(crate::error::ServiceError::Validation(
                            "missing private echo registration".into(),
                        ));
                    };
                    envelopes.push((destination.clone(), ciphertext, registration_id));
                    continue;
                }
            }
            let ciphertext = match Self::encrypt_in_group(
                plaintext,
                sender_cert,
                destination,
                group_id,
                &mut staged,
                &mut identities,
                shape,
            )
            .await
            {
                Ok(ciphertext) => ciphertext,
                Err(
                    error @ (CryptoError::KeyVerificationPending { .. }
                    | CryptoError::UntrustedIdentity {
                        new_identity_key: None,
                        ..
                    }),
                ) => {
                    if shape.padded_usmc_size().is_some() {
                        return Err(error.into());
                    }
                    if blocked.is_none()
                        || matches!(error, CryptoError::KeyVerificationPending { .. })
                    {
                        blocked = Some(error);
                    }
                    continue;
                }
                Err(error) => return Err(crate::error::ServiceError::Crypto(error)),
            };
            validate_sealed_body_size(ciphertext.len(), MAX_SEALED_BODY_BYTES)?;
            let record = staged
                .load_session(destination)
                .await
                .map_err(|e| {
                    crate::error::ServiceError::Crypto(CryptoError::Protocol(e.to_string()))
                })?
                .ok_or_else(|| {
                    crate::error::ServiceError::Validation("missing staged session".into())
                })?;
            let registration_id = record.remote_registration_id().map_err(|e| {
                crate::error::ServiceError::Crypto(CryptoError::Protocol(e.to_string()))
            })?;
            if registration_id == 0 {
                return Err(crate::error::ServiceError::Validation(
                    "staged session has no registration id".into(),
                ));
            }
            envelopes.push((destination.clone(), ciphertext, registration_id));
        }
        if envelopes.is_empty() {
            if let Some(error) = blocked {
                return Err(crate::error::ServiceError::Crypto(error));
            }
        } else {
            permit
                .start()
                .map_err(crate::error::ServiceError::Storage)?;
            staged.commit().await.map_err(|e| {
                crate::error::ServiceError::Crypto(CryptoError::Protocol(e.to_string()))
            })?;
        }
        Ok(envelopes)
    }

    /// Prepare a mailbox envelope in memory. A trust refusal leaves both
    /// the send journal and the ratchet untouched.
    pub(crate) async fn encrypt_for_submission(
        plaintext: &[u8],
        sender_cert: &SenderCertificate,
        destination: &ProtocolAddress,
        base: &crate::crypto::SignalStore,
        permit: &crate::services::gateway::submission::SubmissionPermit,
    ) -> Result<Vec<u8>, crate::error::ServiceError> {
        let mut staged = super::super::store::StagedSignalStore::new(base.clone());
        let mut identities = staged.clone();
        let ciphertext = Self::encrypt(
            plaintext,
            sender_cert,
            destination,
            &mut staged,
            &mut identities,
        )
        .await?;
        permit
            .start()
            .map_err(crate::error::ServiceError::Storage)?;
        staged
            .commit()
            .await
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        Ok(ciphertext)
    }

    /// Encrypt plaintext to sealed sender format.
    ///
    /// This is the simplest way to send a sealed sender message. It encrypts
    /// the plaintext, creates the USMC, and produces the final sealed envelope.
    ///
    /// # Arguments
    ///
    /// * `plaintext` - The message content to encrypt
    /// * `sender_cert` - The sender's certificate (obtained from server)
    /// * `destination` - The recipient's protocol address
    /// * `session_store` - Session storage for the encryption
    /// * `identity_store` - Identity key storage
    ///
    /// # Returns
    ///
    /// The encrypted sealed sender message bytes.
    pub async fn encrypt<S, I>(
        plaintext: &[u8],
        sender_cert: &SenderCertificate,
        destination: &ProtocolAddress,
        session_store: &mut S,
        identity_store: &mut I,
    ) -> Result<Vec<u8>, CryptoError>
    where
        S: SessionStore,
        I: IdentityKeyStore,
    {
        tracing::debug!(
            destination = %destination,
            plaintext_len = plaintext.len(),
            "SealedSender: starting encryption"
        );

        let mut rng = OsRng.unwrap_err();
        let now = SystemTime::now();

        tracing::debug!(destination = %destination, "SealedSender: calling sealed_sender_encrypt");
        let result = sealed_sender_encrypt(
            destination,
            sender_cert,
            plaintext,
            session_store,
            identity_store,
            now,
            &mut rng,
        )
        .await
        .map_err(|e| {
            tracing::error!(
                destination = %destination,
                error = %e,
                "SealedSender: encryption failed"
            );
            encryption_error(e)
        })?;

        tracing::debug!(
            destination = %destination,
            ciphertext_len = result.len(),
            "SealedSender: encryption complete"
        );
        Ok(result)
    }

    /// [`Self::encrypt`] with the USMC's group id set (Signal's `groupId`),
    /// libsignal's `sealed_sender_encrypt` otherwise verbatim. A pairwise copy
    /// of a channel message names its channel there, inside the sealed layer,
    /// so a recipient that cannot decrypt it still knows where the loss
    /// belongs.
    async fn encrypt_in_group<S, I>(
        plaintext: &[u8],
        sender_cert: &SenderCertificate,
        destination: &ProtocolAddress,
        group_id: Option<&[u8]>,
        session_store: &mut S,
        identity_store: &mut I,
        shape: SealedBatchShape,
    ) -> Result<Vec<u8>, CryptoError>
    where
        S: SessionStore,
        I: IdentityKeyStore,
    {
        if group_id.is_none() && shape.padded_usmc_size().is_none() {
            return Self::encrypt(
                plaintext,
                sender_cert,
                destination,
                session_store,
                identity_store,
            )
            .await;
        }
        let failed = encryption_error;
        let mut rng = OsRng.unwrap_err();
        let sender_address = ProtocolAddress::new(
            sender_cert.sender_uuid().map_err(failed)?.to_owned(),
            sender_cert.sender_device_id().map_err(failed)?,
        );
        let message = message_encrypt(
            plaintext,
            destination,
            &sender_address,
            session_store,
            identity_store,
            SystemTime::now(),
            &mut rng,
        )
        .await
        .map_err(failed)?;
        if let Some(size) = shape.padded_usmc_size() {
            return seal_padded_usmc(
                message.message_type(),
                message.serialize().to_vec(),
                sender_cert,
                destination,
                group_id,
                identity_store,
                size,
            )
            .await;
        }
        let usmc = UnidentifiedSenderMessageContent::new(
            message.message_type(),
            sender_cert.clone(),
            message.serialize().to_vec(),
            ContentHint::Default,
            group_id.map(<[u8]>::to_vec),
        )
        .map_err(failed)?;
        sealed_sender_encrypt_from_usmc(destination, &usmc, identity_store, &mut rng)
            .await
            .map_err(failed)
    }

    /// Create UnidentifiedSenderMessageContent from pre-encrypted message.
    ///
    /// Use this when you already have an encrypted message (WhisperMessage or
    /// PreKeyMessage) and want to wrap it in sealed sender format.
    ///
    /// # Arguments
    ///
    /// * `msg_type` - The type of the inner message (Whisper or PreKey)
    /// * `sender_cert` - The sender's certificate
    /// * `contents` - The encrypted message bytes
    /// * `content_hint` - Hint about the content type for recipient
    /// * `group_id` - Optional group ID for group messages
    ///
    /// # Returns
    ///
    /// The USMC ready for encryption with `encrypt_from_content()`.
    pub fn create_content(
        msg_type: CiphertextMessageType,
        sender_cert: SenderCertificate,
        contents: Vec<u8>,
        content_hint: ContentHint,
        group_id: Option<Vec<u8>>,
    ) -> Result<UnidentifiedSenderMessageContent, CryptoError> {
        UnidentifiedSenderMessageContent::new(
            msg_type,
            sender_cert,
            contents,
            content_hint,
            group_id,
        )
        .map_err(|e| CryptoError::Protocol(e.to_string()))
    }

    /// Encrypt a pre-built USMC to sealed sender format.
    ///
    /// This is useful when sending to multiple recipients - you can create the
    /// USMC once and encrypt it for each recipient.
    ///
    /// # Arguments
    ///
    /// * `usmc` - The UnidentifiedSenderMessageContent to encrypt
    /// * `destination` - The recipient's protocol address
    /// * `identity_store` - Identity key storage
    ///
    /// # Returns
    ///
    /// The encrypted sealed sender message bytes.
    pub async fn encrypt_from_content<I>(
        usmc: &UnidentifiedSenderMessageContent,
        destination: &ProtocolAddress,
        identity_store: &I,
    ) -> Result<Vec<u8>, CryptoError>
    where
        I: IdentityKeyStore,
    {
        let mut rng = OsRng.unwrap_err();

        sealed_sender_encrypt_from_usmc(destination, usmc, identity_store, &mut rng)
            .await
            .map_err(|e| CryptoError::EncryptionFailed(e.to_string()))
    }
}
