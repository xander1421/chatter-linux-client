//! Logout callback wiring.

use std::sync::Arc;

use slint::ComponentHandle;

use chatter_core::client::ChatterClient;

use crate::MainWindow;

/// Reset every session-scoped UI field, overlay, media buffer, and task
/// subscriber before showing the login view.
pub(crate) fn clear_session_ui(w: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    super::session_tasks::abort_session_event_subscribers();
    crate::bin_ui::decode_cache::on_logout();
    ui_ctx.clear_now_playing();
    crate::bin_ui::features::sidebar::clear_saved_messages(w);
    crate::bin_ui::features::chat::open::nav_history::clear(w);
    crate::bin_ui::features::composer::reset_session(w, ui_ctx);
    crate::bin_ui::features::chat_actions::close_media_overlays(w);
    crate::bin_ui::features::modals::clear_channel_settings_session(w);

    let host = w.global::<crate::ModalHostState>();
    host.set_friends_my_code("".into());
    host.set_friends_qr_code_image(slint::Image::default());
    host.set_friends_show_qr(false);
    host.set_friends_code_status("".into());
    host.set_friends_code_input("".into());
    host.set_friends_request_note("".into());
    host.set_friends_loading(false);
    host.set_friends_show_add(false);
    host.set_friends_modal_tab("friends".into());

    let chat = w.global::<crate::ChatPane>();
    chat.set_link_confirm_url("".into());
    chat.set_call_confirm_open(false);
    chat.set_call_confirm_video(false);
    chat.set_delete_confirm_count(0);
    chat.set_delete_confirm_sender("".into());
    chat.set_delete_confirm_timestamp("".into());
    chat.set_delete_confirm_everyone(false);
    chat.set_delete_choosing(false);
    chat.set_reaction_picker_visible(false);
    chat.set_context_menu_visible(false);
    chat.set_mention_autocomplete_visible(false);

    let sidebar = w.global::<crate::SidebarPane>();
    sidebar.set_row_context_menu_open(false);
    sidebar.set_section_context_menu_open(false);
    sidebar.set_mobile_show_chat(false);

    let search = w.global::<crate::SearchPane>();
    search.set_unified_search_open(false);
    search.set_unified_search_query("".into());

    let call = w.global::<crate::CallView>();
    call.set_device_picker_visible(false);
    #[cfg(feature = "call-ui")]
    crate::bin_ui::features::calls::clear_shield_confirmation(w);
    call.set_shield_confirmation_open(false);
    call.set_calls_more_menu_visible(false);
    call.set_call_history_selecting(false);

    let activity = w.global::<crate::ActivityUi>();
    activity.set_offline(false);
    activity.set_restored(false);

    w.global::<crate::AuthFlow>().set_is_signed_in(false);
    w.set_current_view("login".into());
    crate::bin_ui::features::back::reset_to_chats(w);
    let auth = w.global::<crate::AuthFlow>();
    auth.set_login_password("".into());
    auth.set_login_pin("".into());
    auth.set_login_loading(false);
    auth.set_login_error("".into());
}

pub fn wire_logout(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    // Session expiry uses the same native password/PIN recovery screen. Read
    // authoritative state again on the UI thread so queued old events cannot
    // route a newly authenticated account back to login.
    let mut auth_rx = ui_ctx.subscribe_auth_snapshots();
    let recovery_client = ui_ctx.clone();
    let recovery_window = window.as_weak();
    // Deduplicate by session_revision so subsequent AuthState broadcasts while
    // already on the login screen (e.g. `login_verifying` during PoW re-login)
    // never re-run `clear_session_ui` for the same ended/unlinked session.
    let handled_ended_revision = Arc::new(std::sync::atomic::AtomicU64::new(0));
    tokio::spawn(async move {
        loop {
            match auth_rx.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
            let state = recovery_client.auth_snapshot();
            if state.current_user_id.is_some() {
                continue;
            }
            let revision = state.session_revision;
            if state.session_ended
                && handled_ended_revision.load(std::sync::atomic::Ordering::SeqCst) == revision
            {
                continue;
            }
            let client = recovery_client.clone();
            let weak = recovery_window.clone();
            let handled = handled_ended_revision.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let state = client.auth_snapshot();
                if state.current_user_id.is_some() || state.session_revision != revision {
                    return;
                }
                if let Some(w) = weak.upgrade() {
                    crate::bin_ui::features::sidebar::clear_saved_messages(&w);
                    if !state.session_ended {
                        return;
                    }
                    if handled.swap(revision, std::sync::atomic::Ordering::SeqCst) == revision {
                        return;
                    }
                    super::session_tasks::abort_session_event_subscribers();
                    crate::bin_ui::decode_cache::on_logout();
                    clear_session_ui(&w, &client);
                    w.global::<crate::AuthFlow>()
                        .set_login_error(state.login_error.unwrap_or_default().into());
                }
            });
        }
    });

    let ui_ctx = ui_ctx.clone();
    let weak_window = window.as_weak();

    window
        .global::<crate::SettingsPane>()
        .on_settings_logout(move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak_window.clone();

            tokio::spawn(async move {
                if let Err(error) = ui_ctx.logout().await {
                    tracing::warn!(%error, "Could not log out");
                    let message = error.user_message();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade() {
                            w.set_toast_message(message.into());
                            w.set_toast_variant("error".into());
                            w.set_toast_visible(true);
                        }
                    });
                    return;
                }
                // Abort session-scoped UI EventBus subscribers before leaving the session.
                super::session_tasks::abort_session_event_subscribers();
                // The next account must not be shown this one's avatars and media.
                crate::bin_ui::decode_cache::on_logout();

                // Switch to login view
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        clear_session_ui(&w, &ui_ctx);
                        w.global::<crate::AuthFlow>().set_login_username("".into());
                    }
                });
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::domain::ids::UserId;
    use chatter_core::system::{Directories, keyring::NO_KEYRING_MARKER};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const CHILD_MARKER: &str = "CHATTER_UI_LOGOUT_TEST_CHILD";
    const FIXTURE_COMPLETED: &str = "logout fixture completed";

    fn run_isolated_logout_test(test_name: &str) {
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
            .expect("spawn isolated logout test");
        let deadline = Instant::now() + Duration::from_secs(45);
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => break Err("child exceeded 45-second timeout".to_owned()),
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

    fn pump(w: &MainWindow) {
        let scale = w.window().scale_factor();
        w.window()
            .dispatch_event(slint::platform::WindowEvent::Resized {
                size: slint::LogicalSize::new(1000.0, 800.0)
                    .to_physical(scale)
                    .to_logical(scale),
            });
        slint::Timer::single_shot(std::time::Duration::from_millis(60), || {
            slint::quit_event_loop().unwrap();
        });
        w.run().unwrap();
    }

    #[test]
    fn clear_session_ui_resets_cross_account_state_and_reopening_find_tab_regenerates() {
        let test_name = format!(
            "{}::clear_session_ui_resets_cross_account_state_and_reopening_find_tab_regenerates",
            module_path!().split_once("::").unwrap().1
        );
        if std::env::var(CHILD_MARKER).ok().as_deref() != Some(test_name.as_str()) {
            run_isolated_logout_test(&test_name);
            return;
        }
        unsafe {
            std::env::set_var("CHATTER_NO_KEYRING", "1");
            std::env::set_var("CHATTER_DB_PASSPHRASE", "logout-ui-fixture");
            std::env::set_var("CHATTER_HEADLESS", "1");
        }
        i_slint_backend_testing::init_integration_test_with_system_time();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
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
        client.testing_set_logged_in(UserId::new(), 1, "Account A".into());
        let w = MainWindow::new().unwrap();
        w.set_current_view("main".into());
        w.global::<crate::AuthFlow>().set_is_signed_in(true);

        let qr_img = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(8, 8));
        let host = w.global::<crate::ModalHostState>();
        host.set_friends_my_code("chatter://connect/account-a".into());
        host.set_friends_qr_code_image(qr_img.clone());
        host.set_friends_show_qr(true);
        host.set_friends_code_status("Account A status".into());
        host.set_friends_code_input("chatter://connect/peer".into());
        host.set_friends_request_note("Account A note".into());
        host.set_friends_loading(true);
        host.set_friends_show_add(true);
        host.set_friends_modal_tab("find".into());
        host.set_channel_settings_icon_preview(qr_img);
        host.set_channel_settings_has_icon_preview(true);

        let chat = w.global::<crate::ChatPane>();
        chat.set_link_confirm_url("https://account-a.invalid".into());
        chat.set_call_confirm_open(true);
        chat.set_call_confirm_video(true);
        chat.set_delete_confirm_count(2);
        chat.set_reaction_picker_visible(true);
        chat.set_context_menu_visible(true);
        chat.set_mention_autocomplete_visible(true);
        chat.set_mini_player_loaded(true);
        chat.set_mini_player_elsewhere(true);
        chat.set_mini_player_title("Account A Voice Note".into());
        chat.set_mini_player_sender("Account A".into());
        chat.set_current_playing_attachment_id("att-a".into());
        chat.set_is_media_playing(true);

        let sidebar = w.global::<crate::SidebarPane>();
        sidebar.set_row_context_menu_open(true);
        sidebar.set_section_context_menu_open(true);
        sidebar.set_active_tab("contacts".into());

        let search = w.global::<crate::SearchPane>();
        search.set_unified_search_open(true);

        let call = w.global::<crate::CallView>();
        call.set_device_picker_visible(true);
        call.set_shield_confirmation_open(true);

        let activity = w.global::<crate::ActivityUi>();
        activity.set_offline(true);
        activity.set_restored(true);

        clear_session_ui(&w, &client);

        assert_eq!(w.get_current_view().as_str(), "login");
        assert!(!w.global::<crate::AuthFlow>().get_is_signed_in());

        let host = w.global::<crate::ModalHostState>();
        assert!(host.get_friends_my_code().is_empty());
        assert_eq!(host.get_friends_qr_code_image().size().width, 0);
        assert!(!host.get_friends_show_qr());
        assert!(host.get_friends_code_status().is_empty());
        assert!(host.get_friends_code_input().is_empty());
        assert!(host.get_friends_request_note().is_empty());
        assert!(!host.get_friends_loading());
        assert!(!host.get_friends_show_add());
        assert_eq!(host.get_friends_modal_tab().as_str(), "friends");
        assert_eq!(host.get_channel_settings_icon_preview().size().width, 0);
        assert!(!host.get_channel_settings_has_icon_preview());

        let chat = w.global::<crate::ChatPane>();
        assert!(chat.get_link_confirm_url().is_empty());
        assert!(!chat.get_call_confirm_open());
        assert!(!chat.get_call_confirm_video());
        assert_eq!(chat.get_delete_confirm_count(), 0);
        assert!(!chat.get_reaction_picker_visible());
        assert!(!chat.get_context_menu_visible());
        assert!(!chat.get_mention_autocomplete_visible());
        assert!(!chat.get_mini_player_loaded());
        assert!(!chat.get_mini_player_elsewhere());
        assert!(chat.get_mini_player_title().is_empty());
        assert!(chat.get_mini_player_sender().is_empty());
        assert!(chat.get_current_playing_attachment_id().is_empty());
        assert!(!chat.get_is_media_playing());

        let sidebar = w.global::<crate::SidebarPane>();
        assert!(!sidebar.get_row_context_menu_open());
        assert!(!sidebar.get_section_context_menu_open());
        assert_eq!(sidebar.get_active_tab().as_str(), "chats");

        assert!(!w.global::<crate::SearchPane>().get_unified_search_open());
        let call = w.global::<crate::CallView>();
        assert!(!call.get_device_picker_visible());
        assert!(!call.get_shield_confirmation_open());

        let activity = w.global::<crate::ActivityUi>();
        assert!(!activity.get_offline());
        assert!(!activity.get_restored());

        // Sign in as Account B and open FindTab: empty my-code & show-qr=false
        // must trigger fresh generate-code and generate-qr callbacks.
        client.testing_set_logged_out();
        client.testing_set_logged_in(UserId::new(), 1, "Account B".into());

        let code_calls = Arc::new(AtomicUsize::new(0));
        let qr_calls = Arc::new(AtomicUsize::new(0));
        let code_hit = code_calls.clone();
        let qr_hit = qr_calls.clone();
        let gen_code_done = Arc::new(AtomicBool::new(false));
        let gen_code_flag = gen_code_done.clone();

        w.global::<crate::ModalHostState>()
            .on_friends_generate_code(move |_| {
                code_hit.fetch_add(1, Ordering::SeqCst);
                gen_code_flag.store(true, Ordering::SeqCst);
            });
        w.global::<crate::ModalHostState>()
            .on_friends_generate_qr(move |_| {
                qr_hit.fetch_add(1, Ordering::SeqCst);
            });

        w.set_current_view("main".into());
        w.global::<crate::AuthFlow>().set_is_signed_in(true);
        w.global::<crate::ModalHostState>()
            .set_friends_show_add(true);
        w.global::<crate::SidebarPane>()
            .set_active_tab("contacts".into());
        pump(&w);

        assert!(
            gen_code_done.load(Ordering::SeqCst) && code_calls.load(Ordering::SeqCst) >= 1,
            "reopening FindTab for Account B must trigger generate-code"
        );
        assert!(
            qr_calls.load(Ordering::SeqCst) >= 1,
            "reopening FindTab for Account B must trigger generate-qr"
        );
        // Also verify MainStatusNotices did not flash a stale Connection restored.
        assert!(!w.global::<crate::ActivityUi>().get_offline());
        assert!(!w.global::<crate::ActivityUi>().get_restored());

        eprintln!("{FIXTURE_COMPLETED}");
    }

    #[test]
    fn device_unlinked_routes_to_login_once_without_livelock_or_dropping_drafts() {
        let test_name = format!(
            "{}::device_unlinked_routes_to_login_once_without_livelock_or_dropping_drafts",
            module_path!().split_once("::").unwrap().1
        );
        if std::env::var(CHILD_MARKER).ok().as_deref() != Some(test_name.as_str()) {
            run_isolated_logout_test(&test_name);
            return;
        }
        unsafe {
            std::env::set_var("CHATTER_NO_KEYRING", "1");
            std::env::set_var("CHATTER_DB_PASSPHRASE", "logout-unlink-fixture");
            std::env::set_var("CHATTER_HEADLESS", "1");
        }
        i_slint_backend_testing::init_integration_test_with_system_time();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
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
        let user = UserId::new();
        client.testing_set_logged_in(user, 2, "Linked Device".into());

        // Enter the conversation and autosave a draft (exact UI flow) before unlink.
        let channel = chatter_core::domain::ids::ChannelId::new();
        let channel_key = channel.to_string();
        client.select_conversation(chatter_core::state::ActiveConversation::Channel(channel));
        client.swap_composer_draft(
            "",
            chatter_core::client::ComposerDraft::default(),
            &channel_key,
        );
        client.autosave_composer_draft(chatter_core::client::ComposerDraft {
            text: "keep me across unlink".into(),
            reply: None,
        });

        let w = MainWindow::new().unwrap();
        w.set_current_view("main".into());
        w.global::<crate::AuthFlow>().set_is_signed_in(true);
        w.global::<crate::ChatPane>()
            .set_composer_text("keep me across unlink".into());
        wire_logout(&w, &client);

        // Trigger DeviceUnlinked and pump the event loop.
        client.testing_set_device_unlinked();
        let rev_after_unlink = client.session_revision();
        for _ in 0..3 {
            pump(&w);
        }

        assert_eq!(w.get_current_view().as_str(), "login");
        assert!(!w.global::<crate::AuthFlow>().get_is_signed_in());
        assert!(
            w.global::<crate::AuthFlow>()
                .get_login_error()
                .contains("This device was unlinked"),
            "expected unlinked banner, got {:?}",
            w.global::<crate::AuthFlow>().get_login_error()
        );
        assert!(
            w.global::<crate::ChatPane>().get_composer_text().is_empty(),
            "UI composer text must be cleared on unlink"
        );
        assert_eq!(
            client.active_conversation(),
            chatter_core::state::ActiveConversation::None,
            "in-memory active conversation must be cleared on unlink"
        );
        // Critical Bug #1 invariant: clear_session_ui must NOT bump session_revision
        // and re-trigger wire_logout in a livelock.
        assert_eq!(
            client.session_revision(),
            rev_after_unlink,
            "DeviceUnlinked triggered repeated session_revision bumps (livelock)"
        );

        // Subsequent AuthState broadcasts while still on the login screen (e.g.
        // login_verifying during PoW re-login) must not clear an in-progress login.
        w.global::<crate::AuthFlow>().set_login_loading(true);
        client.testing_set_login_verifying(true);
        pump(&w);
        assert!(
            w.global::<crate::AuthFlow>().get_login_loading(),
            "login_verifying broadcast while session_ended must not re-run clear_session_ui"
        );
        client.testing_set_login_verifying(false);

        // Sign back in as the same account: preserved draft must still be loadable,
        // and a second DeviceUnlinked must still route cleanly to login.
        client.testing_set_logged_in(user, 3, "Relinked Device".into());
        let restored = client.swap_composer_draft(
            "",
            chatter_core::client::ComposerDraft::default(),
            &channel_key,
        );
        assert_eq!(
            restored.text, "keep me across unlink",
            "DeviceUnlinked must preserve persisted drafts flushed before teardown"
        );

        w.set_current_view("main".into());
        w.global::<crate::AuthFlow>().set_is_signed_in(true);
        client.testing_set_device_unlinked();
        let rev_after_second = client.session_revision();
        for _ in 0..3 {
            pump(&w);
        }
        assert_eq!(w.get_current_view().as_str(), "login");
        assert_eq!(client.session_revision(), rev_after_second);

        eprintln!("{FIXTURE_COMPLETED}");
    }
}
