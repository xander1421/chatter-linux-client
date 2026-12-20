//! Cryptographic operations for attachments.

use crate::media::performance_trace as trace;
use zeroize::Zeroizing;

use crate::domain::attachment::ContentLocation;
use crate::domain::ids::AttachmentId;
use chatter_attachment_crypto::KEY_SET_LENGTH;
use chatter_attachment_crypto::SecureBuffer;
use chatter_attachment_crypto::StreamingDecryptor;
use chatter_attachment_crypto::decrypt_zero_copy;

use super::{AttachmentError, AttachmentService, attachment_file_path};

impl AttachmentService {
    /// Decrypt attachment content to memory.
    ///
    /// Reads encrypted content from filesystem safely via `std::fs::read` and
    /// decrypts it to a `SecureBuffer` that auto-zeroizes when dropped.
    ///
    /// **Security**: The decrypted plaintext exists ONLY in memory
    /// and is automatically wiped when the buffer goes out of scope.
    pub fn decrypt_to_memory(
        &self,
        attachment_id: &AttachmentId,
    ) -> Result<SecureBuffer, AttachmentError> {
        let _decrypt = trace::section(c"chatter.media.crypto.memory");
        // Get attachment metadata
        let attachment = self
            .attachment_repo
            .get(attachment_id)
            .map_err(|e| AttachmentError::StorageError(e.to_string()))?
            .ok_or_else(|| {
                AttachmentError::InvalidAttachment(format!(
                    "Attachment {} not found",
                    attachment_id
                ))
            })?;

        // Must be on filesystem
        if attachment.content_location != ContentLocation::OnFilesystem {
            return Err(AttachmentError::InvalidAttachment(
                "Attachment content not on filesystem - download first".to_string(),
            ));
        }

        // Get encryption keys
        let encryption_key = attachment
            .encryption_key
            .as_ref()
            .ok_or_else(|| AttachmentError::DecryptionError("No encryption key".to_string()))?;
        let digest = attachment.encryption_iv.as_ref().ok_or_else(|| {
            AttachmentError::DecryptionError("No digest for verification".to_string())
        })?;

        if encryption_key.len() != KEY_SET_LENGTH {
            return Err(AttachmentError::DecryptionError(format!(
                "Invalid key length: expected {}, got {}",
                KEY_SET_LENGTH,
                encryption_key.len()
            )));
        }

        // Read ciphertext safely from filesystem without unsafe mmap.
        let file_path = attachment_file_path(attachment_id);
        tracing::debug!(
            file_path = %file_path.display(),
            "Reading ciphertext from filesystem"
        );

        let read = trace::section(c"chatter.media.io.read");
        let ciphertext = std::fs::read(&file_path).map_err(|e| {
            AttachmentError::FileError(format!(
                "Failed to read attachment file {}: {}",
                file_path.display(),
                e
            ))
        })?;
        drop(read);

        // Convert keys to fixed-size arrays (zeroized on drop).
        let mut key = Zeroizing::new([0u8; KEY_SET_LENGTH]);
        key.copy_from_slice(encryption_key);
        let mut digest_arr = [0u8; 32];
        if digest.len() >= 32 {
            digest_arr.copy_from_slice(&digest[..32]);
        } else {
            digest_arr[..digest.len()].copy_from_slice(digest);
        }

        tracing::debug!(
            ciphertext_len = ciphertext.len(),
            plaintext_size = attachment.metadata.size,
            "Decrypting attachment to memory"
        );

        let crypto = trace::section(c"chatter.media.crypto.auth_decrypt");
        let plaintext = decrypt_zero_copy(
            ciphertext,
            &key,
            &digest_arr,
            attachment.metadata.size as usize,
        )
        .map_err(|e| AttachmentError::DecryptionError(e.to_string()))?;
        drop(crypto);

        tracing::info!(
            plaintext_len = plaintext.len(),
            "Decrypted attachment to secure buffer"
        );

        // Validate incoming media (MP4/WebP structure) before renderers parse it.
        // Buffer is wrapped first so the plaintext is zeroized on the error path.
        let buffer = SecureBuffer::new(plaintext);
        let _validate = trace::section(c"chatter.media.media_validate");
        super::sanitize::validate_media(buffer.as_slice())?;

        Ok(buffer)
    }

    /// Decrypt attachment using true streaming I/O.
    ///
    /// Uses `StreamingDecryptor`, which reads in 512KB chunks. Two passes:
    /// SHA256 and HMAC-SHA256 over the whole file first, AES-CBC only once
    /// both have matched.
    ///
    /// ## Memory Usage
    ///
    /// For an 874MB attachment: ~512KB buffer (not 1.7GB like decrypt_zero_copy).
    /// The output plaintext still requires memory, but the ciphertext is never
    /// fully loaded — it streams from the file.
    ///
    pub fn decrypt_streaming(
        &self,
        attachment_id: &AttachmentId,
    ) -> Result<SecureBuffer, AttachmentError> {
        let _decrypt = trace::section(c"chatter.media.crypto.streaming");
        let start = std::time::Instant::now();
        tracing::info!("Starting streaming decryption");

        // Get attachment metadata
        let attachment = self
            .attachment_repo
            .get(attachment_id)
            .map_err(|e| AttachmentError::StorageError(e.to_string()))?
            .ok_or_else(|| {
                AttachmentError::InvalidAttachment(format!(
                    "Attachment {} not found",
                    attachment_id
                ))
            })?;

        // Must be on filesystem
        if attachment.content_location != ContentLocation::OnFilesystem {
            return Err(AttachmentError::InvalidAttachment(
                "Attachment content not on filesystem - download first".to_string(),
            ));
        }

        // Get encryption keys
        let encryption_key = attachment
            .encryption_key
            .as_ref()
            .ok_or_else(|| AttachmentError::DecryptionError("No encryption key".to_string()))?;
        let digest = attachment.encryption_iv.as_ref().ok_or_else(|| {
            AttachmentError::DecryptionError("No digest for verification".to_string())
        })?;

        if encryption_key.len() != KEY_SET_LENGTH {
            return Err(AttachmentError::DecryptionError(format!(
                "Invalid key length: expected {}, got {}",
                KEY_SET_LENGTH,
                encryption_key.len()
            )));
        }

        // Convert keys to fixed-size arrays (zeroized on drop).
        let mut key = Zeroizing::new([0u8; KEY_SET_LENGTH]);
        key.copy_from_slice(encryption_key);
        let mut digest_arr = [0u8; 32];
        if digest.len() >= 32 {
            digest_arr.copy_from_slice(&digest[..32]);
        } else {
            digest_arr[..digest.len()].copy_from_slice(digest);
        }

        // Open file for streaming (BufReader for efficient I/O)
        let file_path = attachment_file_path(attachment_id);
        let stat = trace::section(c"chatter.media.io.stat");
        let file_size = std::fs::metadata(&file_path)
            .map_err(|e| AttachmentError::FileError(format!("Failed to stat file: {}", e)))?
            .len() as usize;
        drop(stat);

        tracing::debug!(
            file_path = %file_path.display(),
            file_size = file_size,
            plaintext_size = attachment.metadata.size,
            "Opening file for streaming decryption"
        );

        let open = trace::section(c"chatter.media.io.open");
        let file = std::fs::File::open(&file_path).map_err(|e| {
            AttachmentError::FileError(format!(
                "Failed to open attachment file {}: {}",
                file_path.display(),
                e
            ))
        })?;
        drop(open);
        let reader = std::io::BufReader::with_capacity(512 * 1024, file);

        // Use StreamingDecryptor — verify pass, then decrypt pass, 512KB chunks
        let mut decryptor = StreamingDecryptor::new(
            reader,
            &key,
            &digest_arr,
            attachment.metadata.size as usize,
            file_size,
        );

        let crypto = trace::section(c"chatter.media.crypto.streaming_read_auth_decrypt");
        let plaintext = decryptor
            .decrypt_all()
            .map_err(|e| AttachmentError::DecryptionError(e.to_string()))?;
        drop(crypto);

        let total_elapsed = start.elapsed();
        let size_mb = plaintext.len() as f64 / (1024.0 * 1024.0);
        tracing::info!(
            plaintext_len = plaintext.len(),
            total_ms = total_elapsed.as_millis(),
            throughput_mbps = format_args!("{:.1}", size_mb / total_elapsed.as_secs_f64()),
            "Decrypted attachment via streaming"
        );

        // Validate incoming media (MP4/WebP structure) before renderers parse it.
        let buffer = SecureBuffer::new(plaintext);
        let _validate = trace::section(c"chatter.media.media_validate");
        super::sanitize::validate_media(buffer.as_slice())?;

        Ok(buffer)
    }

    /// Open a random-access decryptor for streaming playback (e.g. video).
    ///
    /// Verifies the whole-file HMAC/digest up front (streaming, no plaintext
    /// materialized), then returns a [`CbcRangeDecryptor`] backed by safe
    /// positioned file reads (`pread`/`seek_read`). The caller (media pipeline)
    /// pulls decrypted ranges on demand, so playback starts without decrypting
    /// the whole file into memory.
    ///
    /// **Security**: authentication happens here, before any range is served.
    pub fn open_range_decryptor(
        &self,
        attachment_id: &AttachmentId,
    ) -> Result<super::CbcRangeDecryptor, AttachmentError> {
        let _range = trace::section(c"chatter.media.crypto.range_open");
        let attachment = self
            .attachment_repo
            .get(attachment_id)
            .map_err(|e| AttachmentError::StorageError(e.to_string()))?
            .ok_or_else(|| {
                AttachmentError::InvalidAttachment(format!(
                    "Attachment {} not found",
                    attachment_id
                ))
            })?;

        if attachment.content_location != ContentLocation::OnFilesystem {
            return Err(AttachmentError::InvalidAttachment(
                "Attachment content not on filesystem - download first".to_string(),
            ));
        }

        let encryption_key = attachment
            .encryption_key
            .as_ref()
            .ok_or_else(|| AttachmentError::DecryptionError("No encryption key".to_string()))?;
        let digest = attachment.encryption_iv.as_ref().ok_or_else(|| {
            AttachmentError::DecryptionError("No digest for verification".to_string())
        })?;
        if encryption_key.len() != KEY_SET_LENGTH {
            return Err(AttachmentError::DecryptionError(format!(
                "Invalid key length: expected {}, got {}",
                KEY_SET_LENGTH,
                encryption_key.len()
            )));
        }

        let mut key = Zeroizing::new([0u8; KEY_SET_LENGTH]);
        key.copy_from_slice(encryption_key);
        let mut digest_arr = [0u8; 32];
        if digest.len() >= 32 {
            digest_arr.copy_from_slice(&digest[..32]);
        } else {
            digest_arr[..digest.len()].copy_from_slice(digest);
        }

        let plaintext_size = attachment.metadata.size as usize;
        let file_path = attachment_file_path(attachment_id);
        let stat = trace::section(c"chatter.media.io.stat");
        let file_size = std::fs::metadata(&file_path)
            .map_err(|e| AttachmentError::FileError(format!("Failed to stat file: {}", e)))?
            .len() as usize;
        drop(stat);

        // Auth pass (A1): HMAC + digest over the whole ciphertext. Streaming,
        // no AES, no plaintext buffer — cheap relative to a full decrypt.
        {
            let open = trace::section(c"chatter.media.io.open");
            let file = std::fs::File::open(&file_path).map_err(|e| {
                AttachmentError::FileError(format!(
                    "Failed to open attachment file {}: {}",
                    file_path.display(),
                    e
                ))
            })?;
            drop(open);
            let reader = std::io::BufReader::with_capacity(512 * 1024, file);
            let mut verifier =
                StreamingDecryptor::new(reader, &key, &digest_arr, plaintext_size, file_size);
            let _auth = trace::section(c"chatter.media.crypto.range_read_auth");
            verifier
                .verify()
                .map_err(|e| AttachmentError::DecryptionError(e.to_string()))?;
        }

        // Open a read-only handle to the (now authenticated) ciphertext for
        // safe on-demand positioned range reads (zero unsafe mmap).
        let open = trace::section(c"chatter.media.io.open");
        let file = std::fs::File::open(&file_path).map_err(|e| {
            AttachmentError::FileError(format!(
                "Failed to open attachment file {}: {}",
                file_path.display(),
                e
            ))
        })?;
        drop(open);

        let mut aes_key = Zeroizing::new([0u8; 32]);
        aes_key.copy_from_slice(&key[..32]);
        super::CbcRangeDecryptor::new(file, &aes_key, plaintext_size)
            .map_err(AttachmentError::DecryptionError)
    }

    /// Decrypt attachment using the best method for its size.
    ///
    /// - Small files (<1MB): `decrypt_to_memory`, whole ciphertext in memory
    /// - Large files (>=1MB): `decrypt_streaming`, ciphertext streamed from disk
    ///
    /// Both authenticate the ciphertext before decrypting any of it.
    pub fn decrypt_auto(
        &self,
        attachment_id: &AttachmentId,
    ) -> Result<SecureBuffer, AttachmentError> {
        let _auto = trace::section(c"chatter.media.crypto.auto");
        // Check file size to pick strategy
        let file_path = attachment_file_path(attachment_id);
        let file_size = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);

        const STREAMING_THRESHOLD: u64 = 1024 * 1024; // 1MB

        if file_size >= STREAMING_THRESHOLD {
            tracing::debug!(
                file_size = file_size,
                "Using streaming decryption (file >= 1MB)"
            );
            self.decrypt_streaming(attachment_id)
        } else {
            self.decrypt_to_memory(attachment_id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::attachment::{Attachment, FileMetadata};
    use crate::storage::{AttachmentRepository, Database};
    use chatter_attachment_crypto::AttachmentCrypto;
    use std::sync::Arc;

    #[test]
    fn decrypt_to_memory_and_open_range_decryptor_roundtrip_without_mmap() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("att.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let repo = Arc::new(AttachmentRepository::new(db));
        let svc = AttachmentService::new_local(repo.clone());

        let plaintext = b"chatter attachment plaintext payload without unsafe mmap!".to_vec();
        let encrypted = AttachmentCrypto::encrypt(&plaintext).unwrap();

        let id = AttachmentId::new();
        super::super::ensure_attachments_dir().unwrap();
        let file_path = attachment_file_path(&id);
        std::fs::write(&file_path, &encrypted.ciphertext).unwrap();

        let mut att = Attachment::new(
            id,
            FileMetadata::new(
                "note.txt".into(),
                "text/plain".into(),
                plaintext.len() as u64,
            ),
        );
        att.content_location = ContentLocation::OnFilesystem;
        att.encryption_key = Some(encrypted.key.to_vec());
        att.encryption_iv = Some(encrypted.digest.to_vec());
        repo.insert(&att).unwrap();

        let decrypted = svc.decrypt_to_memory(&id).unwrap();
        assert_eq!(decrypted.as_slice(), plaintext.as_slice());

        let streamed = svc.decrypt_streaming(&id).unwrap();
        assert_eq!(streamed.as_slice(), plaintext.as_slice());

        let range = svc.open_range_decryptor(&id).unwrap();
        assert_eq!(range.plaintext_size(), plaintext.len());
        assert_eq!(range.read_range(8, 10), &plaintext[8..18]);
        assert_eq!(range.read_range(0, plaintext.len()), plaintext);

        let _ = std::fs::remove_file(&file_path);
    }
}
