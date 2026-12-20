//! Random-access AES-256-CBC decryption for streaming attachment playback.
//!
//! Lets the media pipeline pull arbitrary plaintext byte-ranges of a large
//! attachment on demand instead of decrypting the whole file into memory
//! before playback starts.
//!
//! File layout: `IV(16) ‖ AES-256-CBC ciphertext (block-aligned, raw/no padding) ‖ HMAC-SHA256(32)`.
//! The AES block loop is [`chatter_attachment_crypto::CbcRangeCipher`]; this
//! type owns the read-only file handle, positioned `pread`/`seek_read` I/O
//! (no `unsafe` mmap / no SIGBUS on truncation), the size checks and the trace probe.
//!
//! ## Security
//!
//! Range reads are **unauthenticated on their own**. The caller MUST verify the
//! whole-file HMAC (via [`chatter_attachment_crypto::StreamingDecryptor::verify`])
//! before constructing this — see `AttachmentService::open_range_decryptor`.

use std::fs::File;
use std::io;

use chatter_attachment_crypto::CbcRangeCipher;

const IV_LEN: usize = 16;
const HMAC_LEN: usize = 32;
const AES_BLOCK: usize = 16;
/// Bounded ciphertext pull window per positioned read (64 KiB of ciphertext
/// blocks + 16-byte CBC chaining prefix).
const RANGE_CHUNK_BYTES: usize = 64 * 1024;

#[cfg(unix)]
fn read_exact_at_offset(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at_offset(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during range read",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset = offset.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Decrypts plaintext byte-ranges of a CBC attachment on demand via safe
/// positioned reads (`pread` on Unix, `seek_read` on Windows).
pub struct CbcRangeDecryptor {
    file: File,
    cipher: CbcRangeCipher,
    plaintext_size: usize,
}

impl CbcRangeDecryptor {
    /// Build from a read-only handle to the on-disk ciphertext and the 32-byte AES key.
    ///
    /// `plaintext_size` is the true decrypted length (raw CBC leaves the last
    /// block zero-padded up to a 16-byte boundary; we never read past this).
    pub fn new(file: File, aes_key: &[u8; 32], plaintext_size: usize) -> Result<Self, String> {
        let meta = file
            .metadata()
            .map_err(|e| format!("failed to stat ciphertext file: {e}"))?;
        let total = usize::try_from(meta.len())
            .map_err(|_| format!("ciphertext file too large: {} bytes", meta.len()))?;
        if total < IV_LEN + HMAC_LEN {
            return Err(format!("ciphertext too small: {total} bytes"));
        }
        let encrypted_len = total - IV_LEN - HMAC_LEN;
        if encrypted_len % AES_BLOCK != 0 {
            return Err(format!(
                "ciphertext not block-aligned: {encrypted_len} bytes"
            ));
        }
        if plaintext_size > encrypted_len {
            return Err(format!(
                "plaintext_size {plaintext_size} exceeds ciphertext {encrypted_len}"
            ));
        }
        let cipher = CbcRangeCipher::new(aes_key);
        Ok(Self {
            file,
            cipher,
            plaintext_size,
        })
    }

    /// Total decrypted size — what the media source reports as stream length.
    #[inline]
    pub fn plaintext_size(&self) -> usize {
        self.plaintext_size
    }

    /// Decrypt plaintext bytes `[off, off + len)`, clamped to `plaintext_size`.
    ///
    /// Returns fewer than `len` bytes (or empty) near/at EOF.
    pub fn read_range(&self, off: usize, len: usize) -> Vec<u8> {
        if off >= self.plaintext_size || len == 0 {
            return Vec::new();
        }
        let mut result = vec![0; len.min(self.plaintext_size - off)];
        let n = self.read_range_into(off, &mut result);
        result.truncate(n);
        result
    }

    /// Fill a caller-owned buffer from an authenticated attachment range.
    ///
    /// Reads only the covering ciphertext blocks plus the single preceding
    /// chaining block (or IV) using safe positioned I/O. If the file is
    /// truncated or unreadable on disk, returns the bytes decrypted before
    /// the error (0 on immediate EOF) instead of crashing with SIGBUS.
    pub fn read_range_into(&self, off: usize, output: &mut [u8]) -> usize {
        // One probe per caller range, never one per AES block or byte.
        let _read =
            crate::media::performance_trace::section(c"chatter.media.crypto.range_read_decrypt");
        if off >= self.plaintext_size || output.is_empty() {
            return 0;
        }
        let end = off.saturating_add(output.len()).min(self.plaintext_size);
        let mut written = 0usize;
        let mut cur = off;
        let mut buf = Vec::new();

        while cur < end {
            let chunk_end = cur.saturating_add(RANGE_CHUNK_BYTES).min(end);
            let chunk_len = chunk_end - cur;
            let start_block = cur / AES_BLOCK;
            let rel_off = cur % AES_BLOCK;
            let end_block = (chunk_end - 1) / AES_BLOCK;
            let num_blocks = end_block - start_block + 1;
            let disk_offset = (start_block as u64) * (AES_BLOCK as u64);
            let read_len = IV_LEN + num_blocks * AES_BLOCK;

            if buf.len() < read_len {
                buf.resize(read_len, 0);
            }
            if let Err(error) = read_exact_at_offset(&self.file, &mut buf[..read_len], disk_offset)
            {
                tracing::warn!(
                    %error,
                    offset = disk_offset,
                    read_len,
                    "Range read failed on attachment ciphertext file"
                );
                break;
            }

            let decrypted = self.cipher.decrypt_range_into(
                &buf[..read_len],
                rel_off + chunk_len,
                rel_off,
                &mut output[written..written + chunk_len],
            );
            written += decrypted;
            cur += decrypted;
            if decrypted < chunk_len {
                break;
            }
        }

        written
    }
}

/// `Read + Seek` adapter over a [`CbcRangeDecryptor`], for consumers that pull
/// bytes through `std::io` (e.g. the rodio audio `Decoder`). Decrypts on demand
/// like the video AppSrc, so audio plays without a full decrypt-to-memory.
///
/// Cheap to construct (`Arc` clone + a cursor); build a fresh one per decoder.
pub struct CbcRangeReader {
    dec: std::sync::Arc<CbcRangeDecryptor>,
    pos: u64,
}

impl CbcRangeReader {
    pub fn new(dec: std::sync::Arc<CbcRangeDecryptor>) -> Self {
        Self { dec, pos: 0 }
    }

    /// Plaintext length — pass as the decoder's byte-length hint for seeking.
    pub fn len(&self) -> u64 {
        self.dec.plaintext_size() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.dec.plaintext_size() == 0
    }
}

impl std::io::Read for CbcRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Seeking past EOF is allowed, so `pos` can exceed usize on 32-bit.
        let off = usize::try_from(self.pos).unwrap_or(usize::MAX);
        let n = self.dec.read_range_into(off, buf);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for CbcRangeReader {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;
        // Offsets come from a decoder parsing a file the sender chose, so the
        // arithmetic is checked rather than trusted not to wrap.
        let new_pos = match pos {
            SeekFrom::Start(o) => Some(o),
            SeekFrom::End(o) => (self.dec.plaintext_size() as u64).checked_add_signed(o),
            SeekFrom::Current(o) => self.pos.checked_add_signed(o),
        };
        // Seeking past EOF is allowed; the next read returns 0 bytes.
        self.pos = new_pos.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek out of range")
        })?;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_attachment_crypto::AttachmentCrypto;
    use std::io::{Read, Seek, SeekFrom, Write};
    use tempfile::NamedTempFile;

    fn make_decryptor(plaintext: &[u8]) -> (std::sync::Arc<CbcRangeDecryptor>, NamedTempFile) {
        let encrypted = AttachmentCrypto::encrypt(plaintext).unwrap();
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&encrypted.ciphertext).unwrap();
        file.flush().unwrap();
        let handle = file.reopen().unwrap();
        let mut aes_key = zeroize::Zeroizing::new([0u8; 32]);
        aes_key.copy_from_slice(&encrypted.key[..32]);
        let dec = CbcRangeDecryptor::new(handle, &aes_key, encrypted.plaintext_size).unwrap();
        (std::sync::Arc::new(dec), file)
    }

    /// Random-access reads must match the plaintext exactly for arbitrary
    /// (offset, len) windows — including block-unaligned and EOF-crossing ones.
    #[test]
    fn read_range_matches_plaintext() {
        // ~300KB so we span many 16-byte blocks and several 64KB pull windows.
        let plaintext: Vec<u8> = (0..300_000usize).map(|i| (i % 251) as u8).collect();
        let encrypted = AttachmentCrypto::encrypt(&plaintext).unwrap();

        let mut file = NamedTempFile::new().unwrap();
        file.write_all(&encrypted.ciphertext).unwrap();
        file.flush().unwrap();
        let handle = file.reopen().unwrap();

        let mut aes_key = zeroize::Zeroizing::new([0u8; 32]);
        aes_key.copy_from_slice(&encrypted.key[..32]);
        let dec = CbcRangeDecryptor::new(handle, &aes_key, encrypted.plaintext_size).unwrap();

        assert_eq!(dec.plaintext_size(), plaintext.len());

        // Fixed edge cases: start, block-unaligned, single byte, whole file,
        // a window that runs off the end, and past-EOF.
        let cases: &[(usize, usize)] = &[
            (0, 16),
            (0, 65536),
            (1, 15),
            (13, 40),
            (16, 16),
            (100_000, 65536),
            (plaintext.len() - 5, 100), // crosses EOF -> clamps to 5 bytes
            (plaintext.len(), 10),      // fully past EOF -> empty
            (0, plaintext.len()),       // whole file
        ];
        for &(off, len) in cases {
            let got = dec.read_range(off, len);
            let mut into = vec![0; len];
            let filled = dec.read_range_into(off, &mut into);
            let end = (off + len).min(plaintext.len());
            let want = if off >= plaintext.len() {
                &[][..]
            } else {
                &plaintext[off..end]
            };
            assert_eq!(got.as_slice(), want, "mismatch at off={off} len={len}");
            assert_eq!(
                &into[..filled],
                want,
                "direct read mismatch at off={off} len={len}"
            );
        }

        // A spread of deterministic pseudo-random windows (no rng dep).
        let mut seed = 0x9e3779b97f4a7c15u64;
        for _ in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let off = (seed >> 17) as usize % plaintext.len();
            let len = 1 + ((seed >> 33) as usize % 70_000);
            let got = dec.read_range(off, len);
            let end = (off + len).min(plaintext.len());
            assert_eq!(
                got.as_slice(),
                &plaintext[off..end],
                "mismatch at off={off} len={len}"
            );
        }
    }

    /// The Read+Seek adapter must reproduce the plaintext under sequential reads
    /// and after seeks (what the audio decoder does).
    #[test]
    fn range_reader_read_and_seek() {
        let plaintext: Vec<u8> = (0..200_000usize).map(|i| (i % 251) as u8).collect();
        let (dec, _keep) = make_decryptor(&plaintext);

        // Sequential read in odd-sized chunks must yield the whole plaintext.
        let mut reader = CbcRangeReader::new(dec.clone());
        assert_eq!(reader.len(), plaintext.len() as u64);
        let mut out = Vec::new();
        let mut buf = [0u8; 7000];
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, plaintext);

        // Seek (Start/End/Current) then read must land on the right bytes.
        let mut reader = CbcRangeReader::new(dec);
        reader.seek(SeekFrom::Start(50_003)).unwrap();
        let mut b = [0u8; 100];
        let n = reader.read(&mut b).unwrap();
        assert_eq!(&b[..n], &plaintext[50_003..50_003 + n]);

        let p = reader.seek(SeekFrom::End(-20)).unwrap();
        assert_eq!(p, plaintext.len() as u64 - 20);
        let n = reader.read(&mut b).unwrap();
        assert_eq!(&b[..n], &plaintext[plaintext.len() - 20..]);

        // Seek past EOF -> read returns 0.
        reader
            .seek(SeekFrom::Start(plaintext.len() as u64 + 999))
            .unwrap();
        assert_eq!(reader.read(&mut b).unwrap(), 0);

        // Offsets a hostile media file can steer a decoder into: errors or
        // EOF, never a wrap or a panic.
        reader.seek(SeekFrom::Start(u64::MAX)).unwrap();
        assert_eq!(reader.read(&mut b).unwrap(), 0);
        assert!(reader.seek(SeekFrom::Current(i64::MAX)).is_err());
        assert!(reader.seek(SeekFrom::End(i64::MIN)).is_err());
    }

    /// Truncating the backing file after construction must return 0 bytes
    /// gracefully via `pread`/`seek_read` rather than raising SIGBUS UB.
    #[test]
    fn truncated_backing_file_returns_gracefully_without_sigbus() {
        let plaintext: Vec<u8> = (0..4096usize).map(|i| (i % 251) as u8).collect();
        let (dec, file) = make_decryptor(&plaintext);

        // Sanity check: readable before truncation.
        assert_eq!(dec.read_range(0, 32), &plaintext[..32]);

        // Truncate the backing file to 0 bytes.
        file.as_file().set_len(0).unwrap();

        // Safe positioned read observes EOF instead of crashing with SIGBUS.
        assert!(dec.read_range(0, 64).is_empty());
        let mut buf = [0u8; 64];
        assert_eq!(dec.read_range_into(0, &mut buf), 0);
    }
}
