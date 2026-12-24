//! PBKDF2-HMAC-SHA512, for chatter-core's database key. Not attachment crypto:
//! it lives here because this crate is optimised in dev builds, where 256,000
//! rounds at O0 made every database open take most of a second.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha512;
use zeroize::Zeroizing;

/// First output block of PBKDF2-HMAC-SHA512 (RFC 8018 section 5.2).
pub fn pbkdf2_hmac_sha512(password: &[u8], salt: &[u8], rounds: u32) -> Zeroizing<[u8; 64]> {
    let prf = Hmac::<Sha512>::new_from_slice(password).expect("HMAC accepts any key length");
    let mut first = prf.clone();
    first.update(salt);
    first.update(&1u32.to_be_bytes());
    let mut block = Zeroizing::new([0u8; 64]);
    block.copy_from_slice(&first.finalize().into_bytes());
    let mut key = block.clone();
    for _ in 1..rounds {
        let mut next = prf.clone();
        next.update(&block[..]);
        block.copy_from_slice(&next.finalize().into_bytes());
        for (k, b) in key.iter_mut().zip(block.iter()) {
            *k ^= b;
        }
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values from Python's `hashlib.pbkdf2_hmac`.
    #[test]
    fn matches_known_answers() {
        for (rounds, expected) in [
            (
                1,
                "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce",
            ),
            (
                4096,
                "d197b1b33db0143e018b12f3d1d1479e6cdebdcc97c5c0f87f6902e072f457b5143f30602641b3d55cd335988cb36b84376060ecd532e039b742a239434af2d5",
            ),
        ] {
            let key = pbkdf2_hmac_sha512(b"password", b"salt", rounds);
            let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(hex, expected);
        }
    }
}
