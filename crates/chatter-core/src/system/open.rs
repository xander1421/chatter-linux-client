//! Open URLs/files externally.
//!
//! Open URLs and files with system handlers using the `open` crate.
//! Works on Linux with xdg-open, and other platforms with their native handlers.

use std::path::Path;

use crate::error::SystemError;

/// External opener for URLs and files.
///
/// Provides methods to open URLs in the default browser, files with their
/// associated applications, and folders in the file manager.
///
/// This struct is stateless - all methods could be standalone functions,
/// but the struct provides a convenient namespace and allows for future
/// extension with configuration options.
///
/// # Example
///
/// ```no_run
/// use chatter_core::system::ExternalOpener;
/// use std::path::Path;
///
/// let opener = ExternalOpener;
///
/// // Open a URL in the default browser
/// opener.open_url("https://example.com")?;
///
/// // Open a folder in the file manager
/// opener.open_folder(Path::new("/home/user/Documents"))?;
/// # Ok::<(), chatter_core::error::SystemError>(())
/// ```
pub struct ExternalOpener;

/// Validate an external URL before handing it to the OS browser opener.
///
/// Accepts ONLY `http` and `https` URLs with a valid host and rejects empty
/// strings, whitespace, and control characters (including characters WHATWG
/// URL parsing would otherwise silently strip such as `\t`, `\r`, `\n`).
pub fn validate_external_url(raw: &str) -> Result<url::Url, SystemError> {
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(SystemError::InvalidUrl(
            "URL must not be empty or contain whitespace or control characters".into(),
        ));
    }

    let parsed =
        url::Url::parse(raw).map_err(|e| SystemError::InvalidUrl(format!("Invalid URL: {e}")))?;

    match parsed.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(SystemError::InvalidUrl(format!(
                "URL scheme '{scheme}' is not allowed; only http and https are accepted"
            )));
        }
    }

    if !parsed.has_host() {
        return Err(SystemError::InvalidUrl(
            "URL must contain a valid host".into(),
        ));
    }

    Ok(parsed)
}

impl ExternalOpener {
    /// Opens a URL in the default web browser.
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to open (must be a valid `http://` or `https://` URL with a host)
    ///
    /// # Errors
    ///
    /// Returns `SystemError::InvalidUrl` if the URL format or scheme is invalid.
    /// Returns `SystemError::OpenUrl` if the URL cannot be opened.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use chatter_core::system::ExternalOpener;
    ///
    /// let opener = ExternalOpener;
    /// opener.open_url("https://example.com")?;
    /// # Ok::<(), chatter_core::error::SystemError>(())
    /// ```
    pub fn open_url(&self, url: &str) -> Result<(), SystemError> {
        let parsed = validate_external_url(url)?;
        open::that(parsed.as_str()).map_err(|e| SystemError::OpenUrl(e.to_string()))
    }

    /// Opens a folder in the default file manager.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the folder to open
    ///
    /// # Errors
    ///
    /// Returns `SystemError::OpenFile` if the folder does not exist or cannot be opened.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use chatter_core::system::ExternalOpener;
    /// use std::path::Path;
    ///
    /// let opener = ExternalOpener;
    /// opener.open_folder(Path::new("/home/user/Documents"))?;
    /// # Ok::<(), chatter_core::error::SystemError>(())
    /// ```
    pub fn open_folder(&self, path: &Path) -> Result<(), SystemError> {
        // Validate path exists and is a directory
        if !path.exists() {
            return Err(SystemError::OpenFile(format!(
                "Folder does not exist: {}",
                path.display()
            )));
        }

        if !path.is_dir() {
            return Err(SystemError::OpenFile(format!(
                "Path is not a directory: {}",
                path.display()
            )));
        }

        open::that(path).map_err(|e| SystemError::OpenFile(e.to_string()))
    }

    /// Opens the folder containing a file and attempts to select the file.
    ///
    /// On Linux, this typically opens the parent folder in the file manager.
    /// Some file managers may also highlight/select the file.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file whose containing folder should be opened
    ///
    /// # Errors
    ///
    /// Returns `SystemError::OpenFile` if the file does not exist or the folder
    /// cannot be opened.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use chatter_core::system::ExternalOpener;
    /// use std::path::Path;
    ///
    /// let opener = ExternalOpener;
    /// // Opens /home/user/Documents and may select document.pdf
    /// opener.reveal_in_folder(Path::new("/home/user/Documents/document.pdf"))?;
    /// # Ok::<(), chatter_core::error::SystemError>(())
    /// ```
    pub fn reveal_in_folder(&self, path: &Path) -> Result<(), SystemError> {
        // Validate path exists
        if !path.exists() {
            return Err(SystemError::OpenFile(format!(
                "File does not exist: {}",
                path.display()
            )));
        }

        // Get parent directory
        let parent = path.parent().ok_or_else(|| {
            SystemError::OpenFile(format!(
                "Cannot determine parent folder of: {}",
                path.display()
            ))
        })?;

        // Try to use xdg-open with select if available (some file managers support it)
        // Fall back to just opening the folder
        // Note: There's no standardized "reveal" on Linux, so we open the parent folder
        open::that(parent).map_err(|e| SystemError::OpenFile(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invalid_url_scheme_and_control_chars_rejected() {
        let opener = ExternalOpener;

        for bad in [
            "",
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "mailto:user@example.com",
            "data:text/html,<script>alert(1)</script>",
            "https://",
            "http://",
            "https://example.com/path with space",
            " https://example.com",
            "https://example.com ",
            "https://example.com/\r\ninjected",
            "https://example.com/\tfoo",
            "https://example.com/\0null",
        ] {
            let result = opener.open_url(bad);
            assert!(
                matches!(result, Err(SystemError::InvalidUrl(_))),
                "Expected InvalidUrl for {bad:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn test_valid_http_and_https_urls_accepted() {
        for good in [
            "http://example.com",
            "https://example.com",
            "https://example.com:8443/path/to/page?q=1&b=2#section",
            "https://[2001:db8::1]/status",
        ] {
            let parsed = validate_external_url(good)
                .unwrap_or_else(|e| panic!("Expected valid URL for {good:?}, got {e:?}"));
            assert!(matches!(parsed.scheme(), "http" | "https"));
            assert!(parsed.has_host());
        }
    }

    #[test]
    fn test_nonexistent_folder() {
        let opener = ExternalOpener;
        let result = opener.open_folder(Path::new("/nonexistent/folder"));
        assert!(result.is_err());
        match result {
            Err(SystemError::OpenFile(msg)) => {
                assert!(msg.contains("does not exist"));
            }
            _ => panic!("Expected OpenFile error"),
        }
    }
}
