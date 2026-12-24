//! Link-device approval modal wiring (primary device side).
//!
//! Pure UI plumbing. All parsing, password verification, and provisioning
//! cipher work lives in `chatter-core`'s `LinkDeviceService`. The flow is:
//!
//! 1. `link-approve-paste-changed(url)` — re-parse URL preview as user
//!    types / pastes. Calls the SDK's `prepare_link_from_url`, stashes
//!    the resulting `PendingDeviceLink` in a shared slot so the submit
//!    handler can consume it, and populates the modal with the device
//!    name + verification code. **The verification code MUST be
//!    displayed and confirmed by the user before submit fires.**
//! 2. `link-approve-submit(password)` — pulls the stashed
//!    `PendingDeviceLink` (move) and calls `approve_link(pending,
//!    SecretString)`. Cannot be invoked without a successful preview,
//!    cannot be replayed (the token is consumed).
//! 3. `link-approve-open` / `-close` — modal lifecycle.

use std::sync::{Arc, Mutex};

use slint::ComponentHandle;

use chatter_core::client::ChatterClient;
use chatter_core::prelude::PendingDeviceLink;
use chatter_core::prelude::SecretString;

use crate::MainWindow;

/// Shared slot for the in-flight pending link.
///
/// `PendingDeviceLink` is `!Clone` and consumed by `approve_link`, so the
/// slot holds an `Option<PendingDeviceLink>` that is filled by the paste
/// handler and `take()`n by the submit handler. The `Mutex` is for sharing
/// across the two callbacks; there is no real concurrency since both
/// callbacks are dispatched on the Slint event loop.
type PendingSlot = Arc<Mutex<Option<PendingDeviceLink>>>;

pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let pending: PendingSlot = Arc::new(Mutex::new(None));
    wire_open(window, pending.clone());
    wire_paste(window, ui_ctx, pending.clone());
    wire_close(window, pending.clone());
    wire_submit(window, ui_ctx, pending);
    #[cfg(target_os = "android")]
    wire_scan(window);
}

/// "Scan QR code": the decoded text goes into the link field and through
/// `link-approve-paste-changed`, the same parse → preview → verification-code
/// → password gate as a pasted link. Nothing is approved by the scan itself.
#[cfg(target_os = "android")]
fn wire_scan(window: &MainWindow) {
    use crate::platform::android::{permissions, qr_scanner};

    let weak = window.as_weak();
    window.global::<crate::AuthFlow>().on_link_approve_scan(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::AuthFlow>().set_link_approve_error("".into());
            if !permissions::has(permissions::CAMERA) {
                w.global::<crate::AuthFlow>().set_link_approve_status(
                    chatter_i18n::tr(
                        "Chatter uses the camera only to read the QR code on your new device.",
                    )
                    .into(),
                );
            }
        }
        let weak = weak.clone();
        crate::rt_handle().spawn(async move {
            let outcome = qr_scanner::scan().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                w.global::<crate::AuthFlow>().set_link_approve_status("".into());
                match outcome {
                    qr_scanner::ScanOutcome::Scanned(text) => {
                        w.global::<crate::AuthFlow>().set_link_approve_url(text.clone().into());
                        w.global::<crate::AuthFlow>().invoke_link_approve_paste_changed(text.into());
                    }
                    qr_scanner::ScanOutcome::Cancelled => {}
                    qr_scanner::ScanOutcome::CameraDenied => w.global::<crate::AuthFlow>().set_link_approve_error(
                        chatter_i18n::tr(
                            "Camera access is off. Paste the link instead, or allow the camera for Chatter in system settings.",
                        )
                        .into(),
                    ),
                }
            });
        });
    });
}

fn wire_open(window: &MainWindow, pending: PendingSlot) {
    let weak = window.as_weak();
    window
        .global::<crate::AuthFlow>()
        .on_link_approve_open(move || {
            if let Some(w) = weak.upgrade() {
                reset(&w, &pending);
                crate::bin_ui::features::back::push(&w, "link-device-approve");
            }
        });
}

fn wire_close(window: &MainWindow, pending: PendingSlot) {
    let weak = window.as_weak();
    window
        .global::<crate::AuthFlow>()
        .on_link_approve_close(move || {
            if let Some(w) = weak.upgrade() {
                reset(&w, &pending);
            }
        });
}

fn wire_paste(window: &MainWindow, ui_ctx: &Arc<ChatterClient>, pending: PendingSlot) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::AuthFlow>()
        .on_link_approve_paste_changed(move |text: slint::SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let s = text.to_string();
            if s.is_empty() {
                *pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                w.global::<crate::AuthFlow>()
                    .set_link_approve_preview_ready(false);
                w.global::<crate::AuthFlow>()
                    .set_link_approve_preview_name("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_approve_preview_server("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_approve_verification_code("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_approve_error("".into());
                return;
            }
            match ui_ctx.prepare_link_from_url(&s) {
                Ok(preview) => {
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_preview_ready(true);
                    w.global::<crate::AuthFlow>().set_link_approve_preview_name(
                        preview.device_name().unwrap_or_default().into(),
                    );
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_preview_server(
                            preview.server_url().unwrap_or_default().into(),
                        );
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_verification_code(preview.verification_code().into());
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_error("".into());
                    *pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(preview);
                }
                Err(e) => {
                    *pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_preview_ready(false);
                    w.global::<crate::AuthFlow>()
                        .set_link_approve_verification_code("".into());
                    // Only show error once user has typed something substantial.
                    if s.len() > 16 {
                        w.global::<crate::AuthFlow>()
                            .set_link_approve_error(e.user_message().into());
                    } else {
                        w.global::<crate::AuthFlow>()
                            .set_link_approve_error("".into());
                    }
                }
            }
        });
}

fn wire_submit(window: &MainWindow, ui_ctx: &Arc<ChatterClient>, pending: PendingSlot) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window.global::<crate::AuthFlow>().on_link_approve_submit(
        move |password: slint::SharedString| {
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            let password = password.to_string();
            let pending = pending.clone();

            if let Some(w) = weak.upgrade() {
                if w.global::<crate::AuthFlow>().get_link_approve_busy() {
                    return;
                }
            }

            // Consume the pending link. If it's already been taken (double-
            // submit, or paste was never successful), bail with a clear error.
            let token = match pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                Some(t) => t,
                None => {
                    if let Some(w) = weak.upgrade() {
                        w.global::<crate::AuthFlow>().set_link_approve_error(
                            chatter_i18n::tr("Paste a link URL first.").into(),
                        );
                    }
                    return;
                }
            };

            if let Some(w) = weak.upgrade() {
                w.global::<crate::AuthFlow>().set_link_approve_busy(true);
                w.global::<crate::AuthFlow>()
                    .set_link_approve_error("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_approve_status(chatter_i18n::tr("Authorizing…").into());
            }

            crate::rt_handle().spawn(async move {
                let secret = SecretString::new(password);
                let result = ui_ctx.approve_link(token, secret).await;
                let weak_for_ui = weak.clone();
                let pending_for_ui = pending.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak_for_ui.upgrade() else {
                        return;
                    };
                    w.global::<crate::AuthFlow>().set_link_approve_busy(false);
                    match result {
                        Ok(approved) => {
                            // Close and confirm with a toast — the app's pattern
                            // for a finished modal action (create-channel,
                            // forward). Leaving it open on "Linked …" read as
                            // stuck (§138). `close` is a no-op if the user
                            // already left the dialog.
                            let message = match approved.device_name.as_deref() {
                                Some(name) => chatter_i18n::trf("Linked {}.", &[&name]),
                                None => chatter_i18n::tr("Linked the new device."),
                            };
                            reset(&w, &pending_for_ui);
                            crate::bin_ui::features::back::close(&w, "link-device-approve");
                            w.set_toast_message(message.into());
                            w.set_toast_variant("success".into());
                            w.set_toast_visible(true);
                        }
                        Err(e) => {
                            let auth = w.global::<crate::AuthFlow>();
                            auth.set_link_approve_status("".into());
                            auth.set_link_approve_error(e.user_message().into());
                            // Restore the pending link on failure (e.g. wrong password/PIN
                            // or transient network error) if the user kept the same preview
                            // open and has not pasted a replacement URL while in-flight.
                            if auth.get_link_approve_preview_ready() {
                                let url = auth.get_link_approve_url().to_string();
                                let mut slot = pending_for_ui
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if slot.is_none() {
                                    *slot = ui_ctx.prepare_link_from_url(&url).ok();
                                }
                            }
                        }
                    }
                });
            });
        },
    );
}

fn reset(w: &MainWindow, pending: &PendingSlot) {
    *pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    w.global::<crate::AuthFlow>()
        .set_link_approve_url("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_password("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_preview_ready(false);
    w.global::<crate::AuthFlow>()
        .set_link_approve_preview_name("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_preview_server("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_verification_code("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_error("".into());
    w.global::<crate::AuthFlow>()
        .set_link_approve_status("".into());
    w.global::<crate::AuthFlow>().set_link_approve_busy(false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::system::{Directories, keyring::NO_KEYRING_MARKER};

    const CHILD_MARKER: &str = "CHATTER_UI_LINK_APPROVE_TEST_CHILD";
    const FIXTURE_COMPLETED: &str = "link_approve fixture completed";

    fn run_isolated(test_name: &str) {
        use std::io::{Read, Seek, SeekFrom};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut stdout = tempfile::tempfile().expect("create child stdout capture");
        let mut stderr = tempfile::tempfile().expect("create child stderr capture");
        let mut child = Command::new(std::env::current_exe().expect("locate UI test executable"))
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env(CHILD_MARKER, test_name)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout.try_clone().unwrap()))
            .stderr(Stdio::from(stderr.try_clone().unwrap()))
            .spawn()
            .expect("spawn isolated link_approve test");
        let deadline = Instant::now() + Duration::from_secs(30);
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => break Err("child exceeded 30-second timeout".to_owned()),
                Err(error) => break Err(format!("polling child failed: {error}")),
            }
        };
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let mut stdout_text = String::new();
        let mut stderr_text = String::new();
        stdout.seek(SeekFrom::Start(0)).unwrap();
        stderr.seek(SeekFrom::Start(0)).unwrap();
        stdout.read_to_string(&mut stdout_text).unwrap();
        stderr.read_to_string(&mut stderr_text).unwrap();
        assert!(
            matches!(&result, Ok(status) if status.success())
                && stderr_text.lines().any(|line| line == FIXTURE_COMPLETED),
            "isolated test {test_name}: {result:?}\nstdout:\n{stdout_text}\nstderr:\n{stderr_text}"
        );
    }

    #[test]
    fn failed_submit_preserves_pending_link_for_password_retry() {
        let test_name = format!(
            "{}::failed_submit_preserves_pending_link_for_password_retry",
            module_path!().split_once("::").unwrap().1
        );
        if std::env::var(CHILD_MARKER).ok().as_deref() != Some(test_name.as_str()) {
            run_isolated(&test_name);
            return;
        }
        unsafe {
            std::env::set_var("CHATTER_NO_KEYRING", "1");
            std::env::set_var("CHATTER_DB_PASSPHRASE", "link-approve-ui-fixture");
            std::env::set_var("CHATTER_HEADLESS", "1");
        }
        i_slint_backend_testing::init_integration_test_with_system_time();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
        crate::init_rt_handle(rt.handle().clone());
        let dir = tempfile::tempdir().unwrap();
        let dirs = Directories::with_base_dir(dir.path().to_owned()).unwrap();
        std::fs::write(
            dirs.database_path()
                .parent()
                .unwrap()
                .join(NO_KEYRING_MARKER),
            b"",
        )
        .unwrap();
        let client = ChatterClient::builder()
            .data_dir(dir.path().to_string_lossy().into_owned())
            .build()
            .unwrap();
        let w = MainWindow::new().unwrap();
        wire(&w, &client);

        // 32-byte URL-safe base64 (43 chars each, no padding) for pub_key and psk.
        let url = "chatter://link?uuid=11111111-1111-4111-8111-111111111111\
            &pub_key=q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6s\
            &psk=zc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc0&name=Test+Desktop";
        let auth = w.global::<crate::AuthFlow>();
        auth.set_link_approve_url(url.into());
        auth.invoke_link_approve_paste_changed(url.into());
        assert!(
            auth.get_link_approve_preview_ready(),
            "valid link URL must populate preview"
        );

        // First submit fails (offline / wrong password).
        auth.invoke_link_approve_submit("wrong-password".into());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while auth.get_link_approve_busy() && std::time::Instant::now() < deadline {
            slint::Timer::single_shot(std::time::Duration::from_millis(25), || {
                slint::quit_event_loop().unwrap();
            });
            w.run().unwrap();
        }
        assert!(!auth.get_link_approve_busy(), "first submit should settle");
        assert!(
            !auth.get_link_approve_error().is_empty(),
            "failed first submit must surface an error"
        );

        // Second submit with corrected password must NOT bounce with "Paste a link URL first.".
        auth.invoke_link_approve_submit("corrected-password".into());
        assert_ne!(
            auth.get_link_approve_error().as_str(),
            "Paste a link URL first.",
            "failed approval must preserve pending link for password retry"
        );
        assert!(
            auth.get_link_approve_busy(),
            "retry submit must enter authorizing state"
        );

        eprintln!("{FIXTURE_COMPLETED}");
    }
}
