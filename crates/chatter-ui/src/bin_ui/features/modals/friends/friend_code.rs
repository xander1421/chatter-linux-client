//! Friend code operations: generate code, QR, copy, connect via code.
//!
//! Privacy-first friend discovery without username search.

use std::sync::Arc;

use slint::{ComponentHandle, SharedString};

use chatter_core::client::{ChatterClient, FriendCodeConnection, FriendCodeConnectionError};

// refresh_sent_requests removed — core emits FriendRequestsUpdated after
// every send/respond/remove and the dispatcher refreshes the sidebar.
use crate::MainWindow;

pub(super) fn generation_current(ctx: &ChatterClient, revision: u64, private_mode: bool) -> bool {
    ctx.session_is_current(revision) && ctx.anon_mode_enabled() == private_mode
}

#[cfg(test)]
#[tokio::test]
async fn friend_code_results_belong_to_one_session_and_shield_mode() {
    use chatter_core::domain::ids::UserId;
    use chatter_core::system::{Directories, keyring::NO_KEYRING_MARKER};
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
        .data_dir(dir.path().to_string_lossy())
        .build()
        .unwrap();
    client.testing_set_logged_in(UserId::new(), 1, "First".into());
    let revision = client.session_revision();
    client.testing_set_anon_mode_for_visibility(false);
    assert!(generation_current(&client, revision, false));
    client.testing_set_anon_mode_for_visibility(true);
    assert!(!generation_current(&client, revision, false));
    assert!(generation_current(&client, revision, true));
    client.testing_set_logged_out();
    assert!(!generation_current(&client, revision, true));
    client.testing_set_logged_in(UserId::new(), 1, "Second".into());
    assert!(!generation_current(&client, revision, true));
}

#[cfg(test)]
#[tokio::test]
async fn connect_via_friend_code_ignores_stale_session_completions() {
    use chatter_core::domain::anon_dm::AnonDmId;
    use chatter_core::domain::ids::UserId;
    use chatter_core::system::{Directories, keyring::NO_KEYRING_MARKER};
    use std::sync::atomic::{AtomicUsize, Ordering};

    i_slint_backend_testing::init_no_event_loop();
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
        .data_dir(dir.path().to_string_lossy())
        .build()
        .unwrap();
    let w = MainWindow::new().unwrap();

    let dm_selections = Arc::new(AtomicUsize::new(0));
    let dm_hits = dm_selections.clone();
    w.global::<crate::SidebarPane>().on_dm_selected(move |_| {
        dm_hits.fetch_add(1, Ordering::SeqCst);
    });

    client.testing_set_logged_in(UserId::new(), 1, "Account A".into());
    let stale_revision = client.session_revision();

    // Account A signs out and Account B signs in before A's friend-code connect resolves.
    client.testing_set_logged_out();
    client.testing_set_logged_in(UserId::new(), 1, "Account B".into());
    let current_revision = client.session_revision();

    let host = w.global::<crate::ModalHostState>();
    host.set_friends_loading(true);
    host.set_friends_code_input("b-input".into());
    host.set_friends_request_note("b-note".into());
    host.set_friends_code_status("Account B status".into());

    let stale_dm = AnonDmId::new();
    for outcome in [
        ConnectOutcome::FriendRequest,
        ConnectOutcome::SecretChat(stale_dm),
        ConnectOutcome::ExistingSecretChat(stale_dm),
        ConnectOutcome::Error("late error".into()),
    ] {
        apply_connect_outcome(&w, &client, stale_revision, outcome);
        assert!(host.get_friends_loading());
        assert_eq!(host.get_friends_code_input().as_str(), "b-input");
        assert_eq!(host.get_friends_request_note().as_str(), "b-note");
        assert_eq!(host.get_friends_code_status().as_str(), "Account B status");
        assert_eq!(dm_selections.load(Ordering::SeqCst), 0);
    }

    // Positive control: a completion from Account B's own revision updates UI & opens DM.
    let b_dm = AnonDmId::new();
    apply_connect_outcome(
        &w,
        &client,
        current_revision,
        ConnectOutcome::SecretChat(b_dm),
    );
    assert!(!host.get_friends_loading());
    assert!(host.get_friends_code_input().is_empty());
    assert!(host.get_friends_request_note().is_empty());
    assert_eq!(dm_selections.load(Ordering::SeqCst), 1);
}

/// Wire callback to generate and display the current user's friend code.
///
/// When private_mode is false: generates `chatter://connect/{user_id}` format.
/// When private_mode is true: generates `chatter://private/{base32}` with embedded keys.
pub(crate) fn wire_generate_friend_code(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx_gen = ui_ctx.clone();

    window
        .global::<crate::ModalHostState>()
        .on_friends_generate_code(move |private_mode: bool| {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_gen.clone();
            let revision = ui_ctx.session_revision();
            std::thread::spawn(move || {
                let result = if private_mode {
                    ui_ctx.generate_private_friend_code()
                } else {
                    ui_ctx.generate_friend_code()
                };
                match result {
                    Ok(code) => {
                        let mode_str = if private_mode { "private" } else { "regular" };
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                if !generation_current(&ui_ctx, revision, private_mode) {
                                    return;
                                }
                                w.global::<crate::ModalHostState>()
                                    .set_friends_my_code(code.into());
                                w.global::<crate::ModalHostState>()
                                    .set_friends_show_qr(false);
                                w.global::<crate::ModalHostState>()
                                    .set_friends_qr_code_image(slint::Image::default());
                                w.global::<crate::ModalHostState>()
                                    .set_friends_code_status("".into());
                                tracing::debug!("Generated {} friend code", mode_str);
                            }
                        });
                    }
                    Err(e) => {
                        let error_msg = e.user_message();
                        tracing::error!("Failed to generate friend code: {}", e);
                        show_generation_error(weak, ui_ctx, revision, private_mode, error_msg);
                    }
                }
            });
        });

    // Wire QR code generation
    wire_generate_qr_code(window, ui_ctx);

    // Wire copy to clipboard
    wire_copy_friend_code(window, ui_ctx);

    // Wire share-to-OS: Android opens the system share sheet; desktop has no
    // such sheet, so it copies instead.
    wire_share_friend_code(window, ui_ctx);

    // Wire paste-from-clipboard (Slint's Ctrl+V is unreliable on Wayland
    // because it reads via a different selection protocol than what
    // wl-copy and arboard-with-wayland-data-control write to).
    wire_paste_friend_code(window, ui_ctx);

    #[cfg(target_os = "android")]
    wire_scan_friend_code(window);
}

/// "Scan QR code": the decoded text lands in the friend-code input exactly
/// as Paste would put it there. Connect still has to be tapped, and goes
/// through the same core code router.
#[cfg(target_os = "android")]
fn wire_scan_friend_code(window: &MainWindow) {
    use crate::platform::android::{permissions, qr_scanner};

    let weak_window = window.as_weak();
    window.global::<crate::ModalHostState>().on_friends_scan_code(move || {
        if let Some(w) = weak_window.upgrade() {
            let rationale = if permissions::has(permissions::CAMERA) {
                String::new()
            } else {
                chatter_i18n::tr("Chatter uses the camera only to read your friend's QR code.")
            };
            w.global::<crate::ModalHostState>().set_friends_code_status(rationale.into());
        }
        let weak = weak_window.clone();
        crate::rt_handle().spawn(async move {
            let outcome = qr_scanner::scan().await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                match outcome {
                    qr_scanner::ScanOutcome::Scanned(text) => {
                        let state = w.global::<crate::ModalHostState>();
                        state.set_friends_code_input(text.trim().into());
                        state.set_friends_code_caret_end_seq(state.get_friends_code_caret_end_seq() + 1);
                        w.global::<crate::ModalHostState>().set_friends_code_status(
                            chatter_i18n::tr("Code scanned — tap connect").into(),
                        );
                    }
                    qr_scanner::ScanOutcome::Cancelled => w.global::<crate::ModalHostState>().set_friends_code_status("".into()),
                    qr_scanner::ScanOutcome::CameraDenied => w.global::<crate::ModalHostState>().set_friends_code_status(
                        chatter_i18n::tr(
                            "Camera access is off. Paste the code instead, or allow the camera for Chatter in system settings.",
                        )
                        .into(),
                    ),
                }
            });
        });
    });
}

/// Read the system clipboard via arboard and push the contents into the
/// friend-code input. Hops onto a worker thread so the arboard read
/// doesn't block the UI; result is dispatched back via
/// `invoke_from_event_loop`.
fn wire_paste_friend_code(window: &MainWindow, _ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    window
        .global::<crate::ModalHostState>()
        .on_friends_paste_code(move || {
            let weak = weak_window.clone();
            #[cfg(target_os = "macos")]
            {
                let text = crate::platform::clipboard::on_main_thread(|| {
                    arboard::Clipboard::new()
                        .ok()
                        .and_then(|mut c| c.get_text().ok())
                })
                .ok()
                .flatten();
                apply_pasted_friend_code(weak, text);
            }
            #[cfg(not(target_os = "macos"))]
            std::thread::spawn(move || {
                // Prefer wl-paste for Wayland (matches the wl-copy used in
                // `wire_copy_friend_code`). Fall back to xclip on X11, then
                // arboard as a final attempt.
                let text = std::process::Command::new("wl-paste")
                    .arg("--no-newline")
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    .or_else(|| {
                        std::process::Command::new("xclip")
                            .args(["-selection", "clipboard", "-o"])
                            .output()
                            .ok()
                            .filter(|o| o.status.success())
                            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                    })
                    .or_else(|| {
                        #[cfg(feature = "desktop")]
                        {
                            arboard::Clipboard::new()
                                .ok()
                                .and_then(|mut c| c.get_text().ok())
                        }
                        #[cfg(not(feature = "desktop"))]
                        {
                            None::<String>
                        }
                    })
                    .or_else(|| {
                        // Android has none of the tools above; read the framework
                        // clipboard directly (OPEN-ITEMS §112f).
                        #[cfg(target_os = "android")]
                        {
                            match crate::platform::android::clipboard::get_text() {
                                Ok(t) => t,
                                Err(e) => {
                                    tracing::error!("Paste: clipboard read failed: {}", e);
                                    None
                                }
                            }
                        }
                        #[cfg(not(target_os = "android"))]
                        {
                            None::<String>
                        }
                    });
                apply_pasted_friend_code(weak, text);
            });
        });
}

fn apply_pasted_friend_code(weak: slint::Weak<MainWindow>, text: Option<String>) {
    let Some(text) = text else {
        tracing::warn!("Paste: no clipboard tool succeeded");
        show_code_status(
            weak,
            chatter_i18n::tr("Clipboard unavailable. Enter the code manually."),
        );
        return;
    };
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        tracing::warn!("Paste: clipboard empty");
        show_code_status(weak, chatter_i18n::tr("Clipboard is empty."));
        return;
    }
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            let state = w.global::<crate::ModalHostState>();
            state.set_friends_code_input(trimmed.into());
            state.set_friends_code_caret_end_seq(state.get_friends_code_caret_end_seq() + 1);
            w.global::<crate::ModalHostState>()
                .set_friends_code_status(chatter_i18n::tr("Pasted from clipboard").into());
        }
    });
}

/// Wire callback to generate QR code image for the friend code.
fn wire_generate_qr_code(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx_qr = ui_ctx.clone();

    window
        .global::<crate::ModalHostState>()
        .on_friends_generate_qr(move |private_mode: bool| {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_qr.clone();
            let revision = ui_ctx.session_revision();
            // QR encoding and PNG decoding can be expensive for a private code.
            std::thread::spawn(move || {
                let result = if private_mode {
                    ui_ctx.generate_private_friend_qr(150)
                } else {
                    ui_ctx.generate_friend_qr(150)
                };
                match result {
                    Ok(png_bytes) => {
                        // Decode PNG outside UI thread - this is image processing work
                        let decoded = chatter_core::media::ImageProcessor::decode_untrusted(
                            &png_bytes,
                        )
                        .map(|img| {
                            let rgba = img.into_rgba8();
                            let (width, height) = rgba.dimensions();
                            let pixels = rgba.into_raw();
                            (pixels, width, height)
                        });

                        match decoded {
                            Ok((pixels, width, height)) => {
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(w) = weak.upgrade() {
                                        if !generation_current(&ui_ctx, revision, private_mode) {
                                            return;
                                        }
                                        // UI thread only: create Slint buffer from pre-decoded pixels
                                        let mut buffer =
                                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
                                                width, height,
                                            );
                                        buffer.make_mut_bytes().copy_from_slice(&pixels);

                                        let image = slint::Image::from_rgba8(buffer);
                                        w.global::<crate::ModalHostState>()
                                            .set_friends_qr_code_image(image);
                                        w.global::<crate::ModalHostState>()
                                            .set_friends_show_qr(true);
                                        w.global::<crate::ModalHostState>()
                                            .set_friends_code_status("".into());
                                        tracing::debug!("Generated QR code image");
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::error!("Failed to decode QR code PNG: {}", e);
                                show_generation_error(
                                    weak,
                                    ui_ctx,
                                    revision,
                                    private_mode,
                                    chatter_i18n::tr("Couldn't display QR code. Try Copy instead."),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to generate QR code: {}", e);
                        show_generation_error(
                            weak,
                            ui_ctx,
                            revision,
                            private_mode,
                            chatter_i18n::tr("Couldn't create QR code. Try Copy instead."),
                        );
                    }
                }
            });
        });
}

fn show_code_status(weak: slint::Weak<MainWindow>, message: String) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::ModalHostState>()
                .set_friends_code_status(message.into());
        }
    });
}

/// A late failure belongs to the same sign-in and Shield mode as a successful code.
fn show_generation_error(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    revision: u64,
    private_mode: bool,
    message: String,
) {
    let _ = slint::invoke_from_event_loop(move || {
        if !generation_current(&ui_ctx, revision, private_mode) {
            return;
        }
        if let Some(w) = weak.upgrade() {
            w.global::<crate::ModalHostState>()
                .set_friends_code_status(message.into());
        }
    });
}

/// Wire callback to share the friend code through the OS share sheet.
///
/// On Android this opens ACTION_SEND so the code can go straight into another
/// app. On desktop there is no system share sheet, so it copies to the
/// clipboard — the same effect as Copy, with a share-flavoured status.
fn wire_share_friend_code(window: &MainWindow, _ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();

    window
        .global::<crate::ModalHostState>()
        .on_friends_share_code(move || {
            let Some(w) = weak_window.upgrade() else {
                return;
            };
            let code = w
                .global::<crate::ModalHostState>()
                .get_friends_my_code()
                .to_string();
            if code.is_empty() {
                tracing::warn!("No friend code to share");
                return;
            }

            #[cfg(target_os = "android")]
            {
                match crate::platform::android::share::share_text(&code) {
                    Ok(()) => {
                        tracing::info!("Opened share sheet for friend code");
                    }
                    Err(e) => {
                        tracing::error!("Share sheet failed, copying instead: {}", e);
                        match crate::platform::clipboard::set_text(
                            &chatter_i18n::tr("Friend code"),
                            &code,
                            false,
                        ) {
                            Ok(()) => w.global::<crate::ModalHostState>().set_friends_code_status(
                                chatter_i18n::tr("Copied to clipboard!").into(),
                            ),
                            Err(_) => w.global::<crate::ModalHostState>().set_friends_code_status(
                                chatter_i18n::tr("Couldn't share — use Copy").into(),
                            ),
                        }
                    }
                }
            }

            #[cfg(not(target_os = "android"))]
            {
                let code_clone = code.clone();
                let weak_copy = weak_window.clone();
                std::thread::spawn(move || {
                    match crate::platform::clipboard::set_text(
                        &chatter_i18n::tr("Friend code"),
                        &code_clone,
                        false,
                    ) {
                        Ok(()) => {
                            show_code_status(
                                weak_copy,
                                chatter_i18n::tr("Copied — paste anywhere to share"),
                            );
                        }
                        Err(e) => {
                            tracing::error!("Share-copy failed: {}", e);
                            show_code_status(
                                weak_copy,
                                chatter_i18n::tr("Couldn't copy — use Show QR"),
                            );
                        }
                    }
                });
            }
        });
}

/// Wire callback to copy friend code to clipboard.
fn wire_copy_friend_code(window: &MainWindow, _ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();

    window
        .global::<crate::ModalHostState>()
        .on_friends_copy_code(move || {
            if let Some(w) = weak_window.upgrade() {
                let code = w
                    .global::<crate::ModalHostState>()
                    .get_friends_my_code()
                    .to_string();
                if !code.is_empty() {
                    // Desktop clipboard access can block while contacting Wayland/X11.
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        let code_clone = code.clone();
                        let weak_copy = weak_window.clone();
                        std::thread::spawn(move || {
                            match crate::platform::clipboard::set_text(
                                &chatter_i18n::tr("Friend code"),
                                &code_clone,
                                false,
                            ) {
                                Ok(()) => {
                                    tracing::info!("Copied friend code to clipboard");
                                    show_code_status(
                                        weak_copy.clone(),
                                        chatter_i18n::tr("Copied to clipboard!"),
                                    );
                                }
                                Err(e) => {
                                    tracing::error!("Failed to copy to clipboard: {}", e);
                                    show_code_status(
                                        weak_copy,
                                        chatter_i18n::tr("Couldn't copy — use Show QR"),
                                    );
                                }
                            }
                        });
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    match crate::platform::clipboard::set_text(
                        &chatter_i18n::tr("Friend code"),
                        &code,
                        false,
                    ) {
                        Ok(()) => {
                            tracing::info!("Copied friend code to clipboard");
                            w.global::<crate::ModalHostState>().set_friends_code_status(
                                chatter_i18n::tr("Copied to clipboard!").into(),
                            );
                        }
                        Err(e) => {
                            tracing::error!("Failed to copy friend code to clipboard: {}", e);
                            w.global::<crate::ModalHostState>().set_friends_code_status(
                                chatter_i18n::tr("Couldn't copy — use Show QR").into(),
                            );
                        }
                    }
                } else {
                    tracing::warn!("No friend code to copy");
                }
            }
        });
}

enum ConnectOutcome {
    FriendRequest,
    SecretChat(chatter_core::domain::anon_dm::AnonDmId),
    ExistingSecretChat(chatter_core::domain::anon_dm::AnonDmId),
    Error(String),
}

fn apply_connect_outcome(
    w: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    revision: u64,
    outcome: ConnectOutcome,
) {
    if !ui_ctx.session_is_current(revision) {
        return;
    }
    let host = w.global::<crate::ModalHostState>();
    host.set_friends_loading(false);
    match outcome {
        ConnectOutcome::FriendRequest => {
            host.set_friends_code_input("".into());
            host.set_friends_request_note("".into());
            host.set_friends_code_status(chatter_i18n::tr("Friend request sent!").into());
        }
        ConnectOutcome::SecretChat(dm_id) => {
            crate::bin_ui::features::sidebar::refresh_chat_list(w, ui_ctx);
            host.set_friends_code_input("".into());
            host.set_friends_request_note("".into());
            host.set_friends_code_status(chatter_i18n::tr("Secret chat started!").into());
            crate::bin_ui::features::back::reset_to_chats(w);
            w.global::<crate::SidebarPane>()
                .invoke_dm_selected(dm_id.to_string().into());
        }
        ConnectOutcome::ExistingSecretChat(id) => {
            host.set_friends_code_input("".into());
            host.set_friends_request_note("".into());
            host.set_friends_code_status(
                chatter_i18n::tr("You already have a secret chat with them.").into(),
            );
            crate::bin_ui::features::back::reset_to_chats(w);
            w.global::<crate::SidebarPane>()
                .invoke_dm_selected(id.to_string().into());
        }
        ConnectOutcome::Error(message) => {
            host.set_friends_code_status(message.into());
        }
    }
}

/// Connect using the code itself to choose a friend request or secret chat.
pub(crate) fn wire_connect_via_friend_code(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx_connect = ui_ctx.clone();

    window
        .global::<crate::ModalHostState>()
        .on_friends_connect_via_code(move |code: SharedString| {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_connect.clone();
            let code_str = code.to_string();
            if code_str.trim().is_empty() {
                if let Some(w) = weak.upgrade() {
                    w.global::<crate::ModalHostState>().set_friends_code_status(
                        chatter_i18n::tr("Enter a friend code first.").into(),
                    );
                }
                return;
            }
            if weak
                .upgrade()
                .is_some_and(|w| w.global::<crate::ModalHostState>().get_friends_loading())
            {
                return;
            }

            let revision = ui_ctx.session_revision();
            let (note, display_name) = weak
                .upgrade()
                .map(|w| {
                    w.global::<crate::ModalHostState>()
                        .set_friends_loading(true);
                    (
                        w.global::<crate::ModalHostState>()
                            .get_friends_request_note()
                            .to_string(),
                        ui_ctx.auth_snapshot().display_name,
                    )
                })
                .unwrap_or_default();
            tokio::spawn(async move {
                let is_private =
                    chatter_core::domain::PrivateFriendCode::is_private_code(&code_str);
                let weak_loading = weak.clone();
                let ui_ctx_loading = ui_ctx.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if !ui_ctx_loading.session_is_current(revision) {
                        return;
                    }
                    if let Some(w) = weak_loading.upgrade() {
                        w.global::<crate::ModalHostState>()
                            .set_friends_loading(true);
                        w.global::<crate::ModalHostState>().set_friends_code_status(
                            if is_private {
                                chatter_i18n::tr("Secret chat is getting ready…")
                            } else {
                                chatter_i18n::tr("Connecting…")
                            }
                            .into(),
                        );
                    }
                });

                let note = note.trim();
                let message = if note.is_empty() { None } else { Some(note) };
                let outcome = match ui_ctx
                    .connect_friend_code(&code_str, message, display_name.as_deref())
                    .await
                {
                    Ok(FriendCodeConnection::FriendRequest(friendship)) => {
                        tracing::info!(
                            "Sent friend request via code to {}",
                            friendship.addressee_id
                        );
                        ConnectOutcome::FriendRequest
                    }
                    Ok(FriendCodeConnection::SecretChat(dm)) => {
                        tracing::info!("Started secret chat {} with {}", dm.id, dm.peer_id);
                        ConnectOutcome::SecretChat(dm.id)
                    }
                    Err(FriendCodeConnectionError::ExistingSecretChat(id)) => {
                        tracing::info!(%id, "Friend code points to an existing secret chat");
                        ConnectOutcome::ExistingSecretChat(id)
                    }
                    Err(error) => {
                        if matches!(
                            error,
                            FriendCodeConnectionError::InvalidCode
                                | FriendCodeConnectionError::UsernameInsteadOfCode
                                | FriendCodeConnectionError::ServerCodeInShield
                                | FriendCodeConnectionError::FriendRequest(
                                    chatter_core::client::UserError::InvalidInput(_)
                                )
                                | FriendCodeConnectionError::FriendRequest(
                                    chatter_core::client::UserError::UserNotFound(_)
                                        | chatter_core::client::UserError::KeyVerificationPending
                                )
                                | FriendCodeConnectionError::SecretChat(
                                    chatter_core::client::AnonDmError::CannotMessageSelf
                                )
                        ) {
                            tracing::info!("Friend code input rejected: {}", error);
                        } else {
                            tracing::error!("Failed to connect via friend code: {}", error);
                        }
                        ConnectOutcome::Error(error.user_message())
                    }
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if !ui_ctx.session_is_current(revision) {
                        return;
                    }
                    if let Some(w) = weak.upgrade() {
                        apply_connect_outcome(&w, &ui_ctx, revision, outcome);
                    }
                });
            });
        });
}
