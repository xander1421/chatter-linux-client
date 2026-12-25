//! Clipboard writes shared by the settings, friend-code and profile UI.

/// Headless UI suites (built with `ui-test-debug`, never shipped) must not touch
/// the desktop clipboard: `wl-copy` daemonizes holding the test's stdout pipe
/// and the gate hangs. In that build every write lands here instead.
#[cfg(feature = "ui-test-debug")]
static TEST_CLIPBOARD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// The last text written to the clipboard by a `ui-test-debug` build.
#[cfg(feature = "ui-test-debug")]
pub fn test_clipboard_text() -> Option<String> {
    TEST_CLIPBOARD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Run a clipboard closure on AppKit's main thread.
///
/// `NSPasteboard.general` is not thread-safe: reading it on a worker while
/// Slint's `TextInput` reads it on the main thread during `Cmd+V` crashes in
/// `-[NSPasteboard _updateTypeCacheIfNeeded]`. Runs inline when already on the
/// main thread so synchronous paste handlers finish before `TextInput` runs;
/// otherwise hops onto Slint's event loop with a bounded wait.
#[cfg(target_os = "macos")]
pub(crate) fn on_main_thread<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if objc2::MainThreadMarker::new().is_some() {
        return Ok(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    slint::invoke_from_event_loop(move || {
        if tx.send(f()).is_err() {
            tracing::debug!("Clipboard caller stopped waiting for main thread");
        }
    })
    .map_err(|e| e.to_string())?;
    rx.recv_timeout(std::time::Duration::from_secs(2))
        .map_err(|e| e.to_string())
}

#[cfg(all(
    not(feature = "ui-test-debug"),
    not(any(target_os = "android", target_os = "ios"))
))]
fn write_arboard_text(text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let owned = zeroize::Zeroizing::new(text.to_owned());
        on_main_thread(move || {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(owned.as_str()))
                .map_err(|e| e.to_string())
        })?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
        clipboard.set_text(text).map_err(|e| e.to_string())
    }
}

/// Run a clipboard tool with `text` on stdin, never in its arguments: any local
/// process can read those from `/proc/<pid>/cmdline`.
#[cfg(all(target_os = "linux", not(feature = "ui-test-debug")))]
fn pipe_text(program: &str, args: &[&str], text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    // `take` closes the pipe after the write, so the tool sees end of input.
    let written = child
        .stdin
        .take()
        .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
    child.wait().is_ok_and(|status| status.success()) && written
}

/// Write text to the system clipboard. Recovery codes use `secret = true`.
pub fn set_text(label: &str, text: &str, secret: bool) -> Result<(), String> {
    #[cfg(feature = "ui-test-debug")]
    {
        let _ = (label, secret);
        *TEST_CLIPBOARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(text.to_owned());
        Ok(())
    }
    #[cfg(not(feature = "ui-test-debug"))]
    system_set_text(label, text, secret)
}

#[cfg(not(feature = "ui-test-debug"))]
fn system_set_text(label: &str, text: &str, secret: bool) -> Result<(), String> {
    if secret {
        return set_secret_text(label, text);
    }

    #[cfg(target_os = "android")]
    return super::android::clipboard::set_text(label, text);

    #[cfg(target_os = "ios")]
    return ios_set_text(text, false);

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let _ = label;
        #[cfg(target_os = "linux")]
        {
            // The explicit type stops wl-copy guessing one from piped content.
            if pipe_text("wl-copy", &["--type", "text/plain"], text)
                || pipe_text("xclip", &["-selection", "clipboard"], text)
            {
                return Ok(());
            }
        }
        write_arboard_text(text)
    }
}

/// Recovery codes unlock a backup, so their clipboard lifetime is limited.
#[cfg(not(feature = "ui-test-debug"))]
fn set_secret_text(label: &str, text: &str) -> Result<(), String> {
    #[cfg(target_os = "ios")]
    {
        let _ = label;
        return ios_set_text(text, true);
    }

    #[cfg(not(target_os = "ios"))]
    {
        #[cfg(target_os = "android")]
        {
            super::android::clipboard::set_secret_text(label, text)?;
            let secret = zeroize::Zeroizing::new(text.to_owned());
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(60));
                clear_android_secret(&secret);
            });
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = label;
            // Keep the write and timed clear on the same desktop backend.
            write_arboard_text(text)?;
        }
        #[cfg(not(target_os = "android"))]
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(60));
            if let Err(e) = slint::invoke_from_event_loop(|| {
                if let Ok(mut clipboard) = arboard::Clipboard::new() {
                    if let Err(e) = clipboard.clear() {
                        tracing::warn!("Failed to auto-clear clipboard: {e}");
                    } else {
                        tracing::info!("Clipboard auto-cleared after 60s");
                    }
                }
            }) {
                tracing::warn!("Failed to auto-clear clipboard: {e}");
            }
        });
        Ok(())
    }
}

/// What the timed clear does with what the clipboard holds now.
#[cfg(any(test, all(target_os = "android", not(feature = "ui-test-debug"))))]
#[derive(Debug, PartialEq)]
enum SecretClip {
    Clear,
    /// The user copied something else since; it is not ours to erase.
    Replaced,
    /// Empty, or Android 10+ hides it because the app is not in front.
    Unreadable,
}

#[cfg(any(test, all(target_os = "android", not(feature = "ui-test-debug"))))]
fn secret_clip(current: Option<&str>, secret: &str) -> SecretClip {
    match current {
        Some(text) if text == secret => SecretClip::Clear,
        Some(_) => SecretClip::Replaced,
        None => SecretClip::Unreadable,
    }
}

/// Clear the clipboard if it still holds `secret`. While it cannot be read, ask
/// again until the user is back in the app, for at most an hour.
#[cfg(all(target_os = "android", not(feature = "ui-test-debug")))]
fn clear_android_secret(secret: &str) {
    use super::android::clipboard;
    for _ in 0..720 {
        let current = match clipboard::get_text() {
            Ok(current) => current.map(zeroize::Zeroizing::new),
            Err(e) => {
                tracing::warn!("Failed to check clipboard for auto-clear: {e}");
                None
            }
        };
        match secret_clip(current.as_ref().map(|text| text.as_str()), secret) {
            SecretClip::Clear => {
                match clipboard::clear() {
                    Ok(()) => tracing::info!("Clipboard auto-cleared"),
                    Err(e) => tracing::warn!("Failed to auto-clear clipboard: {e}"),
                }
                return;
            }
            SecretClip::Replaced => return,
            SecretClip::Unreadable => std::thread::sleep(std::time::Duration::from_secs(5)),
        }
    }
}

#[cfg(all(target_os = "ios", not(feature = "ui-test-debug")))]
fn ios_set_text(text: &str, secret: bool) -> Result<(), String> {
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn chatter_ios_clipboard_set_text(text: *const c_char, secret: bool) -> bool;
    }

    let text = CString::new(text).map_err(|_| "clipboard text contains a NUL byte".to_string())?;
    // The Objective-C bridge dispatches to the main queue when this is called
    // from an async worker (the safety number callback does that).
    if unsafe { chatter_ios_clipboard_set_text(text.as_ptr(), secret) } {
        Ok(())
    } else {
        Err("UIPasteboard rejected clipboard text".into())
    }
}

/// Delete the plaintext copy a mobile picker made for us, once it was read, with
/// the one-selection directory Kotlin's `copyToCache` wraps it in. Desktop pickers
/// return the user's own file, so nothing may call this there.
#[cfg(any(test, target_os = "android", target_os = "ios"))]
pub(crate) fn discard_picked(path: &std::path::Path) {
    if let Err(error) = std::fs::remove_file(path) {
        tracing::warn!(kind = ?error.kind(), "Picked file copy not removed");
    }
    if let Some(selection) = path.parent()
        && selection.parent().and_then(|dir| dir.file_name()) == Some("picked".as_ref())
    {
        let _ = std::fs::remove_dir(selection);
    }
}

#[cfg(all(test, target_os = "linux", not(feature = "ui-test-debug")))]
mod tests {
    use super::pipe_text;

    #[test]
    fn text_reaches_the_tool_on_stdin_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let text = "--clear\nfixture 'code'";
        let script = format!("cat > '{}'", out.display());
        assert!(pipe_text("sh", &["-c", &script], text));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), text);
        assert!(!pipe_text("sh", &["-c", "cat >/dev/null; exit 1"], text));
        assert!(!pipe_text("chatter-no-such-tool", &[], text));
    }
}

#[cfg(test)]
mod secret_tests {
    use super::{SecretClip, discard_picked, secret_clip};

    #[test]
    fn a_picked_copy_goes_with_its_selection_directory_only() {
        let dir = tempfile::tempdir().unwrap();
        let picked = dir.path().join("picked");
        let selection = picked.join("selection_1");
        std::fs::create_dir_all(&selection).unwrap();
        let copy = selection.join("cat.png");
        std::fs::write(&copy, b"x").unwrap();
        discard_picked(&copy);
        assert!(!selection.exists() && picked.is_dir());

        // iOS hands over a file directly in its temporary directory.
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let copy = tmp.join("cat.png");
        std::fs::write(&copy, b"x").unwrap();
        discard_picked(&copy);
        assert!(!copy.exists() && tmp.is_dir());
    }

    #[test]
    fn the_timed_clear_only_takes_back_its_own_secret() {
        assert_eq!(secret_clip(Some("code"), "code"), SecretClip::Clear);
        assert_eq!(secret_clip(Some("other"), "code"), SecretClip::Replaced);
        assert_eq!(secret_clip(None, "code"), SecretClip::Unreadable);
    }
}
