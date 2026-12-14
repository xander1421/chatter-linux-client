//! File picker.
//!
//! Native file dialogs using rfd (Rusty File Dialogs).
//!
//! Linux uses the XDG FileChooser portal. Dialogs are left unparented so
//! Wayland compositors without xdg-foreign can open them.

use std::path::PathBuf;

/// Configuration for file picker dialogs.
#[derive(Clone, Debug, Default)]
pub struct FilePickerConfig {
    /// Dialog title.
    pub title: Option<String>,
    /// File type filters.
    pub filters: Vec<FileFilter>,
    /// Starting directory.
    pub default_path: Option<PathBuf>,
    /// Allow multiple file selection.
    pub multiple: bool,
}

impl FilePickerConfig {
    /// Create a new config with default settings.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the dialog title.
    #[must_use]
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Add a file filter.
    #[must_use]
    pub fn with_filter(mut self, filter: FileFilter) -> Self {
        self.filters.push(filter);
        self
    }

    /// Set multiple filters at once.
    #[must_use]
    pub fn with_filters(mut self, filters: Vec<FileFilter>) -> Self {
        self.filters = filters;
        self
    }

    /// Set the starting directory.
    #[must_use]
    pub fn with_default_path(mut self, path: PathBuf) -> Self {
        self.default_path = Some(path);
        self
    }

    /// Enable multiple file selection.
    #[must_use]
    pub fn with_multiple(mut self, multiple: bool) -> Self {
        self.multiple = multiple;
        self
    }
}

/// File type filter for dialogs.
#[derive(Clone, Debug)]
pub struct FileFilter {
    /// Filter label (e.g., "Images").
    pub name: String,
    /// File extensions without dots (e.g., ["png", "jpg"]).
    pub extensions: Vec<String>,
}

impl FileFilter {
    /// Create a new file filter.
    #[must_use]
    pub fn new(name: impl Into<String>, extensions: Vec<&str>) -> Self {
        Self {
            name: name.into(),
            extensions: extensions.into_iter().map(String::from).collect(),
        }
    }

    /// Filter for image files.
    #[must_use]
    pub fn images() -> Self {
        Self::new(
            "Images",
            vec!["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp"],
        )
    }

    /// Filter for video files.
    #[must_use]
    pub fn videos() -> Self {
        Self::new("Videos", vec!["mp4", "webm", "mov", "avi", "mkv"])
    }

    /// Filter for audio files.
    #[must_use]
    pub fn audio() -> Self {
        Self::new("Audio", vec!["mp3", "wav", "ogg", "flac", "m4a"])
    }

    /// Filter for document files.
    #[must_use]
    pub fn documents() -> Self {
        Self::new("Documents", vec!["pdf", "doc", "docx", "txt", "md", "rtf"])
    }

    /// Filter for all files (no restriction).
    #[must_use]
    pub fn all() -> Self {
        Self::new("All files", vec!["*"])
    }
}

/// Native file picker using rfd.
///
/// Provides async file dialogs for selecting and saving files.
/// All methods are stateless - configuration is passed per call.
pub struct FilePicker;

fn build_dialog(config: &FilePickerConfig) -> rfd::AsyncFileDialog {
    let mut dialog = rfd::AsyncFileDialog::new();
    if let Some(title) = &config.title {
        dialog = dialog.set_title(title);
    }
    if let Some(path) = &config.default_path {
        dialog = dialog.set_directory(path);
    }
    for filter in &config.filters {
        let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        dialog = dialog.add_filter(&filter.name, &extensions);
    }
    dialog
}

/// Whether a native file dialog can be shown at all.
///
/// `rfd` needs a display server. Under `cargo test`, in CI, or over a plain
/// SSH session there is none, and asking for a dialog either blocks waiting
/// for input nobody can give or pops a window on a developer's desktop in the
/// middle of a test run. Both are wrong, so every entry point below
/// short-circuits to "cancelled" instead.
///
/// `CHATTER_HEADLESS=1` forces this on for environments that have a display
/// but still must not open windows (an unattended integration run on a
/// developer machine).
fn dialogs_available() -> bool {
    if std::env::var_os("CHATTER_HEADLESS").is_some() {
        return false;
    }
    if cfg!(test) {
        return false;
    }
    if cfg!(target_os = "linux") {
        let x11 = std::env::var_os("DISPLAY").is_some();
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        return x11 || wayland;
    }
    true
}

#[derive(Debug, thiserror::Error)]
pub enum FilePickerError {
    #[error("XDG desktop FileChooser portal is unavailable")]
    PortalUnavailable,
}

impl FilePickerError {
    pub fn user_message(&self) -> String {
        chatter_i18n::tr(
            "The desktop file picker is unavailable. Check that a file chooser portal is installed and running.",
        )
    }
}

// rfd returns None both for cancellation and for portal/Zenity failure.
// Probe the actual FileChooser interface before handing off to rfd.
async fn check_file_chooser() -> Result<(), FilePickerError> {
    #[cfg(target_os = "linux")]
    {
        let probe = async {
            let connection = zbus::Connection::session().await?;
            let chooser = zbus::Proxy::new(
                &connection,
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                "org.freedesktop.portal.FileChooser",
            )
            .await?;
            chooser.get_property::<u32>("version").await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(5), probe).await {
            Ok(Ok(_)) => {}
            error => {
                tracing::warn!(?error, "XDG desktop FileChooser unavailable");
                // rfd retries a failed portal call with Zenity.
                if !zenity_runnable(std::env::var_os("PATH").as_deref()) {
                    return Err(FilePickerError::PortalUnavailable);
                }
            }
        }
    }
    Ok(())
}

/// Probe the fallback without launching a dialog or changing PATH.
#[cfg(target_os = "linux")]
fn zenity_runnable(path: Option<&std::ffi::OsStr>) -> bool {
    use std::os::unix::ffi::OsStrExt;
    path.into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            let candidate = dir.join("zenity");
            let Ok(name) = std::ffi::CString::new(candidate.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: name owns the terminated path for the duration of access.
            candidate.is_file() && unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
        })
}

impl FilePicker {
    /// Open a single file selection dialog.
    ///
    /// Returns `None` if the user cancels the dialog.
    pub async fn pick_file(config: FilePickerConfig) -> Result<Option<PathBuf>, FilePickerError> {
        if !dialogs_available() {
            tracing::debug!("[file_picker] headless — pick_file resolves to cancelled");
            return Ok(None);
        }
        check_file_chooser().await?;
        tracing::info!("[file_picker] pick_file — opening rfd dialog");
        let result = build_dialog(&config)
            .pick_file()
            .await
            .map(|f| f.path().to_path_buf());
        tracing::info!(
            picked = result.is_some(),
            "[file_picker] pick_file returned"
        );
        Ok(result)
    }

    /// Open a multiple file selection dialog.
    ///
    /// Returns an empty vector if the user cancels the dialog.
    pub async fn pick_files(config: FilePickerConfig) -> Result<Vec<PathBuf>, FilePickerError> {
        if !dialogs_available() {
            tracing::debug!("[file_picker] headless — pick_files resolves to none");
            return Ok(Vec::new());
        }
        check_file_chooser().await?;
        tracing::info!("[file_picker] pick_files — opening rfd dialog");
        let result: Vec<PathBuf> = build_dialog(&config)
            .pick_files()
            .await
            .map(|files| files.into_iter().map(|f| f.path().to_path_buf()).collect())
            .unwrap_or_default();
        tracing::info!(count = result.len(), "[file_picker] pick_files returned");
        Ok(result)
    }

    /// Open a folder selection dialog.
    ///
    /// Returns `None` if the user cancels the dialog.
    pub async fn pick_folder(title: Option<&str>) -> Result<Option<PathBuf>, FilePickerError> {
        if !dialogs_available() {
            tracing::debug!("[file_picker] headless — pick_folder resolves to cancelled");
            return Ok(None);
        }
        check_file_chooser().await?;
        let mut dialog = rfd::AsyncFileDialog::new();

        if let Some(title) = title {
            dialog = dialog.set_title(title);
        }

        Ok(dialog.pick_folder().await.map(|f| f.path().to_path_buf()))
    }

    /// Open a save file dialog.
    ///
    /// Returns `None` if the user cancels the dialog.
    pub async fn save_file(config: FilePickerConfig) -> Result<Option<PathBuf>, FilePickerError> {
        if !dialogs_available() {
            tracing::debug!("[file_picker] headless — save_file resolves to cancelled");
            return Ok(None);
        }
        check_file_chooser().await?;
        let mut dialog = rfd::AsyncFileDialog::new();

        if let Some(title) = &config.title {
            dialog = dialog.set_title(title);
        }

        // Callers pass a suggested file (`downloads/photo.jpg`), not only a
        // folder: split it so the name is prefilled and the folder opened.
        if let Some(path) = &config.default_path {
            match (path.is_dir(), path.parent(), path.file_name()) {
                (false, Some(dir), Some(name)) => {
                    dialog = dialog
                        .set_directory(dir)
                        .set_file_name(name.to_string_lossy());
                }
                _ => dialog = dialog.set_directory(path),
            }
        }

        for filter in &config.filters {
            let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
            dialog = dialog.add_filter(&filter.name, &extensions);
        }

        Ok(dialog.save_file().await.map(|f| f.path().to_path_buf()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_file_filter_images() {
        let filter = FileFilter::images();
        assert_eq!(filter.name, "Images");
        assert!(filter.extensions.contains(&"png".to_string()));
        assert!(filter.extensions.contains(&"jpg".to_string()));
    }

    #[test]
    fn test_file_filter_videos() {
        let filter = FileFilter::videos();
        assert_eq!(filter.name, "Videos");
        assert!(filter.extensions.contains(&"mp4".to_string()));
    }

    #[test]
    fn test_file_filter_audio() {
        let filter = FileFilter::audio();
        assert_eq!(filter.name, "Audio");
        assert!(filter.extensions.contains(&"mp3".to_string()));
    }

    #[test]
    fn test_file_filter_documents() {
        let filter = FileFilter::documents();
        assert_eq!(filter.name, "Documents");
        assert!(filter.extensions.contains(&"pdf".to_string()));
    }

    #[test]
    fn test_config_builder() {
        let config = FilePickerConfig::new()
            .with_title("Select file")
            .with_filter(FileFilter::images())
            .with_multiple(true);

        assert_eq!(config.title, Some("Select file".to_string()));
        assert!(config.multiple);
        assert_eq!(config.filters.len(), 1);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod zenity_fallback_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn zenity_with_mode(dir: &std::path::Path, mode: u32) {
        let file = dir.join("zenity");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn executable_zenity_in_a_later_path_entry_is_found() {
        let dir = tempfile::tempdir().unwrap();
        zenity_with_mode(dir.path(), 0o755);
        let path =
            std::env::join_paths([std::path::Path::new("/nonexistent"), dir.path()]).unwrap();
        assert!(zenity_runnable(Some(path.as_os_str())));
    }

    #[test]
    fn nonexecutable_zenity_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        zenity_with_mode(dir.path(), 0o644);
        assert!(!zenity_runnable(Some(dir.path().as_os_str())));
    }

    #[test]
    fn a_directory_named_zenity_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("zenity")).unwrap();
        assert!(!zenity_runnable(Some(dir.path().as_os_str())));
    }

    #[test]
    fn missing_binary_unset_or_empty_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!zenity_runnable(Some(dir.path().as_os_str())));
        assert!(!zenity_runnable(None));
        assert!(!zenity_runnable(Some(std::ffi::OsStr::new(""))));
    }
}

#[cfg(test)]
mod headless_tests {
    use super::*;

    /// Under `cargo test` no dialog may ever be attempted: the run is
    /// unattended, so a dialog either blocks forever or steals focus from
    /// whoever is at the keyboard.
    #[test]
    fn dialogs_are_never_available_under_test() {
        assert!(!dialogs_available());
    }

    #[tokio::test]
    async fn pickers_resolve_to_cancelled_when_headless() {
        assert!(
            FilePicker::pick_file(FilePickerConfig::new())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            FilePicker::pick_files(FilePickerConfig::new())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(FilePicker::pick_folder(None).await.unwrap().is_none());
        assert!(
            FilePicker::save_file(FilePickerConfig::new())
                .await
                .unwrap()
                .is_none()
        );
    }
}
