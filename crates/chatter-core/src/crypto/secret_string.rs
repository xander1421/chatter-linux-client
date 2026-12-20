//! Secure string wrapper backed by [`zeroize::Zeroizing<String>`].
//!
//! Automatically zeroizes its contents on drop and redacts `Debug`/`Display`
//! output so passphrases, PINs, and tokens never leak to logs or linger in RAM.

use std::fmt;

use zeroize::{Zeroize, Zeroizing};

/// A String wrapper that automatically zeroizes its contents on drop.
///
/// Backed by [`Zeroizing<String>`] with redacted `Debug`/`Display` and
/// explicit cloning to avoid accidental secret duplication.
pub struct SecretString {
    inner: Zeroizing<String>,
}

impl SecretString {
    /// Create a new SecretString from a String.
    ///
    /// The string will be zeroized when this wrapper is dropped.
    pub fn new(secret: String) -> Self {
        Self {
            inner: Zeroizing::new(secret),
        }
    }

    /// Expose the secret value for use.
    ///
    /// Returns a reference to the inner string. Be careful not to
    /// copy this value unnecessarily.
    #[inline]
    pub fn expose_secret(&self) -> &str {
        self.inner.as_str()
    }

    /// Explicitly clone the secret.
    ///
    /// This is intentionally not implementing `Clone` to make copies
    /// explicit and deliberate.
    pub fn clone_secret(&self) -> Self {
        Self::new(self.inner.as_str().to_owned())
    }

    /// Returns the length of the secret.
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns true if the secret is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Explicitly zeroize and clear the secret.
    pub fn zeroize(&mut self) {
        self.inner.zeroize();
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretString")
            .field("inner", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_secret_string_basic() {
        let secret = SecretString::new("test-secret".to_string());
        assert_eq!(secret.expose_secret(), "test-secret");
        assert_eq!(secret.len(), 11);
        assert!(!secret.is_empty());
    }

    #[test]
    fn test_secret_string_debug_redacted() {
        let secret = SecretString::new("super-secret".to_string());
        let debug = format!("{:?}", secret);
        assert!(debug.contains("REDACTED"));
        assert!(!debug.contains("super-secret"));
    }

    #[test]
    fn test_secret_string_display_redacted() {
        let secret = SecretString::new("super-secret".to_string());
        let display = format!("{}", secret);
        assert_eq!(display, "[REDACTED]");
    }

    #[test]
    fn test_secret_string_clone() {
        let secret = SecretString::new("test".to_string());
        let cloned = secret.clone_secret();
        assert_eq!(cloned.expose_secret(), "test");
    }

    #[test]
    fn test_secret_string_zeroize() {
        let mut secret = SecretString::new("test-secret".to_string());
        secret.zeroize();
        assert!(secret.is_empty() || secret.expose_secret().chars().all(|c| c == '\0'));
    }
}
