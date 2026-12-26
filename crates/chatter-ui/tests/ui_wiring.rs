//! VALIDATED-UI headless harness — smoke test.
//!
//! Boots the real `MainWindow` (the generated Slint root, `ui/app.slint`)
//! under the headless testing backend and proves basic round-trips. This is the
//! LAYER-1 (headless-dynamic) foundation for VALIDATED-UI.md.
//!
//! Each `#[test]` runs on its own cargo test thread; `init_no_event_loop()`
//! installs a per-thread testing platform, so tests do not collide.

// The real GIF/send route now includes durable admission and session guards;
// compiling its generic test future needs more than the default query depth.
#![recursion_limit = "256"]

use chatter_ui::MainWindow;
use i_slint_backend_testing as testing;
use slint::ComponentHandle;
// DROPPED-P1s: feature-mirror globals asserted by the anon-mode / AI-template tests.
use chatter_ui::{AiIntegrationGlobal, AnonMode};

/// Route the SQLCipher passphrase through the documented env override so offline
/// `ChatterClient::build()` never touches the OS keyring / Secret Service (absent
/// on a headless CI box). Mirrors `validated.rs::no_keyring_prompts`.
/// Never open a native dialog from a test.
///
/// The picker handlers spawn a real `rfd` dialog. On a developer machine with
/// a display that pops a window mid-run and waits for a human; in CI it just
/// blocks. `CHATTER_HEADLESS` makes every FilePicker entry point resolve to
/// "cancelled" instead.
fn headless_dialogs() {
    unsafe { std::env::set_var("CHATTER_HEADLESS", "1") };
}

///
/// `CHATTER_DB_PASSPHRASE` covers only the database passphrase. With the
/// `mesh` feature `ChatterClient::build` also opens the mesh seal key
/// (`app/services.rs` -> `mesh_store::sealed_store` -> `MeshSealer::from_keyring`),
/// which asked Secret Service directly and popped a desktop unlock prompt on
/// every `--features mesh` run. `CHATTER_NO_KEYRING` is the opt-out both
/// honour (`system::keyring::keyring_disabled`).
fn no_keyring() {
    headless_dialogs();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("CHATTER_NO_KEYRING", "1");
        std::env::set_var("CHATTER_DB_PASSPHRASE", "ui-wiring-harness-passphrase");
    });
}

/// Guard: the harness keeps every keyring reader off the OS keyring — the
/// database passphrase and the mesh seal key alike — whatever directory a
/// test's client is built in.
#[test]
fn harness_never_reaches_the_os_keyring() {
    no_keyring();
    let db = std::path::Path::new("/nonexistent-ui-wiring/chatter.db");
    assert!(
        chatter_core::system::keyring::keyring_disabled(db),
        "a client built by this harness would ask Secret Service for its mesh seal key"
    );
    assert_eq!(
        chatter_core::system::keyring::Keyring::new(db.to_path_buf()).passphrase_source(),
        "CHATTER_DB_PASSPHRASE"
    );
}

/// Install the headless backend for the current test thread. Safe to call once
/// per thread; a second call on the same thread would panic (platform already
/// initialized), which cargo's thread-per-test model avoids.
/// Let a `current-view` change finish its handoff, as the real loop does
/// within a few frames. Since 4877b9e6 the outgoing page holds a window-sized
/// stray-tap blocker (app.slint, `exiting-view`) until AppViewTransition's
/// leave timer fires; a harness that never advances time clicks into it and
/// nothing underneath sees the press.
fn settle_view_handoff() {
    slint::platform::update_timers_and_animations();
    // The 1 ms arrival timer starts the slide. Let it fire before advancing
    // through the animation so geometry queries see the final position.
    testing::mock_elapsed_time(std::time::Duration::from_millis(1));
    slint::platform::update_timers_and_animations();
    testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
    slint::platform::update_timers_and_animations();
}

fn boot() -> MainWindow {
    testing::init_no_event_loop();
    MainWindow::new().expect("MainWindow::new under testing backend")
}

/// Fail with the cause, not the symptom, when the element-query API is inert.
///
/// `ElementHandle` needs debug info that the Slint compiler only emits when
/// the `ui-test-debug` feature is enabled at build time. Without it every query
/// returns nothing, and the assertions here then report a UI that looks
/// structurally broken -- "ThreadPanel was never instantiated", "there are no
/// Rectangles" -- when the only thing wrong is the command line. Check the real
/// precondition first.
fn require_element_queries() {
    assert!(
        chatter_ui::SLINT_DEBUG_INFO_ENABLED,
        "the ElementHandle query API is inert: chatter-ui was built without \
         the ui-test-debug feature, so every element query returns nothing and \
         nothing asserted below can mean anything. Run the UI suites with:\n\n    \
         ./scripts/test-ui.sh\n\n  or directly:\n\n    \
         cargo test -p chatter-ui --features ui-test-debug --test ui_wiring --test ui_layout"
    );
}

#[test]
fn smoke_boots_and_view_roundtrips() {
    let w = boot();
    // current-view is an in-out property on MainWindow. Setting it and reading it
    // back proves the Rust-facing property is live.
    w.set_current_view("register".into());
    assert_eq!(w.get_current_view().as_str(), "register");
    w.set_current_view("login".into());
    assert_eq!(w.get_current_view().as_str(), "login");
    w.set_current_view("main".into());
    assert_eq!(w.get_current_view().as_str(), "main");
}

#[test]
fn register_photo_controls_are_centered_on_phone_and_desktop() {
    require_element_queries();
    let w = boot();
    w.set_current_view("register".into());
    w.global::<chatter_ui::AuthFlow>()
        .set_register_has_avatar(true);
    for (mobile, width) in [(true, 400.0), (false, 1000.0)] {
        w.set_is_mobile_platform(mobile);
        w.window().set_size(slint::LogicalSize::new(width, 860.0));
        settle_view_handoff();
        for label in ["Upload your own photo", "Remove photo"] {
            let control = testing::ElementHandle::find_by_accessible_label(&w, label)
                .find(|e| e.size().width > 0.0 && e.size().height > 0.0)
                .unwrap_or_else(|| panic!("missing visible {label} at width {width}"));
            let center = control.absolute_position().x + control.size().width / 2.0;
            assert!(
                (center - width / 2.0).abs() <= 1.0,
                "{label} centered at {center} in a {width}px window"
            );
        }
    }
}

#[test]
fn smoke_can_query_elements() {
    require_element_queries();
    let w = boot();
    // Prove the element tree is walkable at all: there must be at least one
    // element with a type name. If this returns empty, the whole query layer is
    // dead and every other dynamic assertion is vacuous.
    let any = testing::ElementHandle::find_by_element_type_name(&w, "Rectangle").count();
    assert!(
        any > 0,
        "expected at least one Rectangle in the element tree"
    );
}

// ============================================================================
// LAYER 1b — HANDLER→CORE (offline, real ChatterClient, no server)
//
// The strongest proof we can run without the shared backend: build a REAL
// `ChatterClient` in a throwaway temp dir (build() never connects — connect()
// is a separate call we never make), wire the ACTUAL production callbacks via
// `wire_all`, invoke the callback the UI element fires, and assert the value
// landed in CORE state — not just a local Slint bool. This is exactly the bug
// class VALIDATED-UI hunts: "a settings toggle wired to a LOCAL STUB that never
// hit core". Read-receipts + typing-indicators write a local settings row
// (`sessions().set_bool_setting`), so they need no server and no login.
// ============================================================================

/// Build an offline client + wired window sharing one temp data dir.
/// A current-thread tokio runtime is entered so any `sessions()` DB access that
/// expects a reactor context has one (we never spin the loop).
/// One PROCESS-WIDE test runtime. `chatter_ui::rt_handle` is a global
/// OnceLock — the first test to set it wins, and a per-test Runtime would be
/// DROPPED when that test returns, leaving every later test spawning onto a
/// dead runtime (observed as order-dependent "never persisted" failures under
/// the full suite while passing standalone). A static runtime lives for the
/// whole test process, so the handle is always valid regardless of order.
fn test_rt() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::LazyLock<tokio::runtime::Runtime> =
        std::sync::LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());
    &RT
}

/// Enter the test runtime for the REST of this test thread, as production
/// enters its runtime on the UI thread for the life of the event loop
/// (src/lib.rs desktop `app_main`, Android `android_main`). Handlers the test
/// invokes after setup (`refresh_draft_rows`, the settings AI handlers) call
/// `tokio::spawn`, which needs that ambient context. The guard is leaked on
/// purpose: each libtest test owns its thread, and tokio only requires guards
/// to unwind in LIFO order, which a never-dropped outermost guard satisfies.
fn enter_test_rt() -> &'static tokio::runtime::Runtime {
    let rt = test_rt();
    std::mem::forget(rt.enter());
    rt
}

fn wired_offline() -> (
    &'static tokio::runtime::Runtime,
    tempfile::TempDir,
    std::sync::Arc<chatter_core::client::ChatterClient>,
    MainWindow,
) {
    no_keyring();
    let rt = enter_test_rt();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    // Wire ONLY the settings callbacks (not full `wire_all`, which spawns a
    // call-orchestrator subscriber requiring a live event loop). These are the
    // real production handlers from features/modals/settings.rs.
    chatter_ui::bin_ui::features::modals::settings::wire_settings_callbacks(&w, &client);
    (rt, tmp, client, w)
}

#[test]
fn profile_tracks_outgoing_friend_requests() {
    use chatter_ui::{FriendRequestData, ModalHostState};
    use slint::{ModelRc, VecModel};

    let (_rt, _tmp, client, w) = wired_offline();
    chatter_ui::bin_ui::features::modals::profile::wire_profile_actions(&w, &client);
    let host = w.global::<ModalHostState>();
    let peer = "11111111-1111-4111-8111-111111111111";
    host.set_profile_user_id(peer.into());
    assert!(host.get_profile_request_label().is_empty());
    host.set_friends_sent_requests(ModelRc::new(VecModel::from(vec![FriendRequestData {
        user_id: peer.into(),
        ..Default::default()
    }])));
    assert!(!host.get_profile_request_label().is_empty());
    host.invoke_profile_add_friend();
    assert!(!host.get_profile_loading(), "duplicate send started");

    host.set_profile_user_id("other".into());
    assert!(host.get_profile_request_label().is_empty());
    host.set_profile_user_id(peer.into());
    assert!(!host.get_profile_request_label().is_empty());
    host.set_profile_is_friend(true);
    assert!(host.get_profile_request_label().is_empty());
    host.set_profile_is_friend(false);
    host.set_friends_sent_requests(ModelRc::default());
    assert!(host.get_profile_request_label().is_empty());
}

/// Settings > Privacy > Notification content: the selector's callback reaches
/// core, the level is applied to the running NotificationService, and it
/// survives a restart (core_services.rs loads NOTIFICATION_DETAIL_LEVEL at
/// construction). Default is the private "none".
#[test]
fn settings_notification_detail_level_persists_across_restart() {
    use chatter_core::client::NotificationDetailLevel;
    let (rt, tmp, client, w) = wired_offline();
    assert_eq!(
        client.notification_detail_level(),
        NotificationDetailLevel::None,
        "precondition"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_notification_detail_changed("name_only".into());
    assert_eq!(
        client.notification_detail_level(),
        NotificationDetailLevel::NameOnly
    );
    assert_eq!(
        w.global::<chatter_ui::SettingsPane>()
            .get_settings_notification_detail()
            .as_str(),
        "name_only"
    );

    drop(w);
    drop(client);
    let _guard = rt.enter();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build (restart)");
    assert_eq!(
        client.notification_detail_level(),
        NotificationDetailLevel::NameOnly,
        "detail level did not survive a restart"
    );
}

/// Settings > Appearance > Theme: a pick reaches core, flips the palette the
/// whole UI reads (`Appearance.dark` drives every `Colors` token), and survives
/// a restart.
#[test]
fn settings_theme_pick_persists_and_flips_palette() {
    use chatter_core::client::ThemeMode;
    use slint::ComponentHandle;
    let (rt, tmp, client, w) = wired_offline();
    let appearance = w.global::<chatter_ui::Appearance>();
    assert_eq!(client.theme_mode(), ThemeMode::System, "precondition");

    appearance.invoke_theme_changed("light".into());
    assert_eq!(client.theme_mode(), ThemeMode::Light);
    assert!(
        !appearance.get_dark(),
        "light pick left the dark palette in force"
    );
    appearance.invoke_theme_changed("dark".into());
    assert!(appearance.get_dark());

    drop(w);
    drop(client);
    let _guard = rt.enter();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build (restart)");
    assert_eq!(
        client.theme_mode(),
        ThemeMode::Dark,
        "theme did not survive a restart"
    );
}

#[test]
fn settings_glass_effects_persists_and_restores_before_first_frame() {
    use slint::ComponentHandle;
    let (rt, tmp, client, w) = wired_offline();
    let appearance = w.global::<chatter_ui::Appearance>();
    assert!(client.glass_effects_enabled());
    assert!(appearance.get_glass_effects());

    appearance.invoke_glass_effects_changed(false);
    assert!(!client.glass_effects_enabled());
    assert!(!appearance.get_glass_effects());
    drop(w);
    drop(client);

    let _guard = rt.enter();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline client restart");
    let w = MainWindow::new().expect("restarted window");
    chatter_ui::bin_ui::features::modals::settings::wire_settings_callbacks(&w, &client);
    let appearance = w.global::<chatter_ui::Appearance>();
    assert!(
        !appearance.get_glass_effects(),
        "saved preference must apply before showing the window"
    );
    appearance.invoke_glass_effects_changed(true);
    assert!(client.glass_effects_enabled());
    assert!(appearance.get_glass_effects());
}

#[test]
fn settings_read_receipts_toggle_reaches_core() {
    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();
    // Default is true (get_bool_setting.unwrap_or(true)).
    assert_eq!(
        client.read_receipts_enabled().unwrap(),
        true,
        "precondition"
    );
    // Fire the exact callback the read-receipts Toggle invokes.
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_read_receipts_changed(false);
    assert_eq!(
        client.read_receipts_enabled().unwrap(),
        false,
        "read-receipts toggle did NOT reach core (dead/stub wire)"
    );
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_read_receipts_changed(true);
    assert_eq!(
        client.read_receipts_enabled().unwrap(),
        true,
        "toggle did not flip back on"
    );
}

// ============================================================================
// ELEMENT-QUERY (accessible-label) — proves the labels we added make the
// settings toggles queryable AND that the switch's accessible-checked state
// tracks the bound property. This is the query layer the mission asks for
// (find_by_accessible_label → read state).
// ============================================================================

/// Crown-jewel end-to-end proof. Uses the INTEGRATION testing backend (has an
/// event-loop provider) and pumps the loop once so the conditional SettingsScreen
/// child (gated by settings-open) actually MATERIALIZES — a plain
/// `init_no_event_loop` never renders, so conditional/repeated sub-trees never
/// instantiate and the toggle can't be found. Then:
///   1. the accessible-label we added resolves to exactly one `switch` element,
///   2. its accessible-checked tracks the bound property (display wire), and
///   3. a REAL pointer click traverses the whole chain
///      (Toggle.toggled → SettingsScreen.read-receipts-changed →
///       MainWindow → Rust on_settings_read_receipts_changed) into chatter-core.
///
/// Routing wire, proven dynamically. Pushing "settings" on the modal stack
/// must instantiate the conditional `SettingsScreen` sub-tree
/// (`ui/app.slint  if root.settings-open: SettingsScreen`); closing it must
/// tear the sub-tree down. If that `if`-binding were dead, the element
/// count would never change. The built-in negative control is the pre-set state
/// (count 0).
///
/// NOTE ON HEADLESS LIMITATION: the testing backend instantiates the top of a
/// conditional sub-tree but does NOT lay out its deep interactive descendants
/// without a real render pass — `find_by_element_type_name("SettingsScreen")`
/// returns 1 while the nested `Toggle` widgets are not yet in the tree. So a
/// real `mock_single_click` on the deep toggle is not reachable here; the
/// read-receipts handler→core wire is instead proven by
/// `settings_read_receipts_toggle_reaches_core` (invoke→core), and the full
/// TouchArea→callback chain is verified statically. Single #[test] because the
/// integration backend is once-per-process.
#[test]
fn settings_modal_routing_wire_instantiates_conditional() {
    require_element_queries();
    use slint::ComponentHandle;

    testing::init_integration_test_with_system_time();
    let w = MainWindow::new().expect("MainWindow::new");

    let count_settings =
        || testing::ElementHandle::find_by_element_type_name(&w, "SettingsScreen").count();

    // Force a layout pass (a headless `if` needs one to (de)materialise).
    let pump = |w: &MainWindow| {
        let scale = w.window().scale_factor();
        w.window()
            .dispatch_event(slint::platform::WindowEvent::Resized {
                size: slint::LogicalSize::new(1000.0, 800.0)
                    .to_physical(scale)
                    .to_logical(scale),
            });
        slint::Timer::single_shot(std::time::Duration::from_millis(80), || {
            slint::quit_event_loop().unwrap();
        });
        w.run().unwrap();
    };

    // Negative control: modal not open → SettingsScreen absent.
    pump(&w);
    assert_eq!(
        count_settings(),
        0,
        "SettingsScreen present before the modal was opened"
    );

    // Push Settings → conditional must appear.
    chatter_ui::bin_ui::features::back::push(&w, "settings");
    pump(&w);
    assert_eq!(
        count_settings(),
        1,
        "pushing 'settings' did NOT instantiate SettingsScreen — the \
         `if root.settings-open` routing wire is dead"
    );

    // Something Settings opens keeps it mounted underneath.
    chatter_ui::bin_ui::features::back::push(&w, "sessions");
    pump(&w);
    assert_eq!(
        count_settings(),
        1,
        "Sessions over Settings unmounted Settings"
    );

    // Close it → conditional must tear down (with what it opened).
    chatter_ui::bin_ui::features::back::close(&w, "settings");
    pump(&w);
    assert_eq!(
        count_settings(),
        0,
        "closing Settings did NOT remove SettingsScreen"
    );
}

// ============================================================================
// AVATAR EXCHANGE — display hop (decode → Slint Image → bound property)
//
// The full avatar pipeline is set→encrypt→upload→friend-fetch→decrypt→bind.
// The first four hops are core/server (deferred to live-server). This proves
// the LAST, previously-uncovered hop end-to-end at the Slint boundary: raw
// decoded bytes (exactly what `decrypt` yields) → `avatar_bytes_to_image` →
// the `user-avatar-source` in-property the Avatar element renders. If the
// converter dropped the image or the property alias were dead, this reads back
// a zero-size image.
// ============================================================================

/// A valid 2x2 RGB PNG (red/green pixels). Stands in for decrypted avatar bytes.
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0,
    0, 0, 253, 212, 154, 115, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 192, 240,
    31, 140, 128, 24, 0, 29, 240, 3, 253, 211, 208, 125, 38, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
    96, 130,
];

#[test]
fn avatar_bytes_decode_and_bind_to_display_property() {
    use chatter_ui::bin_ui::converters::avatar_bytes_to_image;
    let w = boot();

    // Positive control: garbage decodes to None (converter is not a passthrough).
    assert!(
        avatar_bytes_to_image(&[1, 2, 3, 4]).is_none(),
        "converter accepted non-image bytes — it isn't actually decoding"
    );

    // Real decrypted-shaped bytes → a real Image.
    let img = avatar_bytes_to_image(TINY_PNG).expect("valid PNG must decode to an Image");
    assert!(
        img.size().width > 0 && img.size().height > 0,
        "decoded avatar has zero size"
    );

    // Bind it to the display property the Avatar element reads.
    w.global::<chatter_ui::SidebarPane>()
        .set_user_avatar_source(img);
    let bound = w
        .global::<chatter_ui::SidebarPane>()
        .get_user_avatar_source();
    assert!(
        bound.size().width > 0 && bound.size().height > 0,
        "user-avatar-source did not retain the bound Image (dead property alias)"
    );
}

#[test]
fn settings_typing_indicators_toggle_reaches_core() {
    let (_rt, _tmp, client, w) = wired_offline();
    assert_eq!(
        client.typing_indicators_enabled().unwrap(),
        true,
        "precondition"
    );
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_typing_indicators_changed(false);
    assert_eq!(
        client.typing_indicators_enabled().unwrap(),
        false,
        "typing-indicators toggle did NOT reach core (dead/stub wire)"
    );
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_typing_indicators_changed(true);
    assert_eq!(
        client.typing_indicators_enabled().unwrap(),
        true,
        "toggle did not flip back on"
    );
}

// ============================================================================
// F-UI-7 (RESOLVED): the "Delete Account" button is no longer a dead wire.
//
// The delete flow can't be driven to completion headlessly (it is async +
// network + routes on the event loop, and `wired_offline` never spins the loop),
// so this proves the wire at two layers, and NAMES which:
//
//  L1 (DYNAMIC, MainWindow boundary): the generated
//      `invoke_settings_delete_account_confirmed` exists and, when invoked,
//      runs the REAL production handler (from wire_settings_callbacks) without
//      panicking. An undeclared/unwired callback would not compile / would be a
//      no-op; this confirms the callback chain main->app->SettingsScreen->Rust
//      is connected.
//
//  L2 (STATIC, reaches-core + confirm-gate): the production handler source wires
//      the CONFIRMED callback to `ChatterClient::delete_account`, and does NOT
//      delete on the first (unconfirmed) click — i.e. deletion is gated behind an
//      explicit confirmation step. The actual server-side deletion is proven
//      end-to-end by validated.rs::v28 (the wrapper really removes the users row).
// ============================================================================
#[test]
fn settings_delete_account_is_wired_behind_confirmation() {
    // ---- L1: callback is declared and reaches the real handler --------------
    let (rt, _tmp, _client, w) = wired_offline();
    // The confirmed handler spawns onto the tokio runtime; enter it so the wire
    // can run (the task is queued, not driven — we assert the wire, not delete).
    let _guard = rt.enter();
    // Must not panic: the confirmed-delete callback is wired to a Rust handler.
    // (Offline + no logged-in user → the handler's async delete resolves to a
    // NotLoggedIn error it surfaces on the loop; we only assert the wire runs.)
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_delete_account_confirmed("irrelevant-password".into());
    // The first-click (unconfirmed) callback must also be wired and safe to call.
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_delete_account();

    // ---- L2: static — confirmed handler reaches the wrapper; gated by confirm -
    let settings_src = concat!(
        include_str!("../src/bin_ui/features/modals/settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/settings/account.rs"),
        include_str!("../src/bin_ui/features/modals/settings/ai.rs"),
        include_str!("../src/bin_ui/features/modals/settings/appearance.rs"),
        include_str!("../src/bin_ui/features/modals/settings/message_backup.rs"),
        include_str!("../src/bin_ui/features/modals/settings/notifications.rs"),
        include_str!("../src/bin_ui/features/modals/settings/privacy.rs"),
        include_str!("../src/bin_ui/features/modals/settings/recovery.rs"),
    );
    assert!(
        settings_src.contains("on_settings_delete_account_confirmed"),
        "settings.rs must register the confirmed-delete handler"
    );
    // The confirmed handler must reach the ChatterClient::delete_account wrapper.
    let confirmed_idx = settings_src
        .find("on_settings_delete_account_confirmed")
        .expect("confirmed handler present");
    let after_confirmed = &settings_src[confirmed_idx..];
    assert!(
        after_confirmed.contains(".delete_account(&password)")
            || after_confirmed.contains(".delete_account("),
        "the confirmed-delete handler must call ChatterClient::delete_account (dead wire otherwise)"
    );

    // The Slint layer must gate the confirmed callback behind an explicit confirm
    // reveal (`show-delete-confirm`) — no deletion without confirmation.
    let screen_src = include_str!("../../../ui/settings/settings_screen.slint");
    let account_src = include_str!("../../../ui/settings/account_settings.slint");
    assert!(
        account_src.contains("if show-delete-confirm: VerticalLayout {")
            && account_src.contains("root.delete-account-confirmed(root.delete-password)")
            && screen_src.contains(
                "delete-account-confirmed(arg0) => { root.delete-account-confirmed(arg0); }"
            ),
        "the Delete button must reveal a confirm step whose Confirm action carries the \
         password to delete-account-confirmed — deletion must be gated behind confirmation"
    );
}

// ============================================================================
// F-UI-1 (RESOLVED for mute): the channel-settings MUTE toggle now persists.
//
//  L1 (DYNAMIC): `on_channel_settings_toggle_mute` runs the real handler without
//      panicking. Offline (no logged-in user / membership) the persist resolves
//      to an error the handler logs; we assert the WIRE runs.
//  L2 (STATIC): the handler calls `mute_conversation` (not just a Slint setter).
//      The real membership persistence is proven by validated.rs::v33.
// ============================================================================
#[test]
fn channel_settings_mute_toggle_reaches_core() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");

    chatter_ui::bin_ui::features::modals::wire_channel_settings(&w, &client);
    // Must not panic: the toggle is wired to a Rust handler that spawns the
    // persist task (the bool-set + persist are deferred onto the event loop /
    // tokio, which this no-event-loop harness does not pump — so we assert the
    // WIRE runs, and leave the persisted-state assertion to validated.rs::v33).
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_toggle_mute(true);

    // ---- L2 static: handler reaches the mute_conversation core method --------
    let src = concat!(
        include_str!("../src/bin_ui/features/modals/channel_settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/actions.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/invites.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/moderation.rs"),
    );
    let idx = src
        .find("on_channel_settings_toggle_mute")
        .expect("mute handler present");
    let after = &src[idx..];
    assert!(
        after.contains(".mute_conversation("),
        "the mute toggle must call ChatterClient::mute_conversation (was a Slint-only bool)"
    );
}

// ============================================================================
// AVATAR CHANGE: profile registration routes into the guarded edit helper.
// Behavior is exercised by avatar_edit's controlled completion fixtures;
// this assertion checks the production registration and persistence boundary.
// ============================================================================
#[test]
fn edit_profile_avatar_change_persists_picked_bytes_on_save() {
    let profile = concat!(
        include_str!("../src/bin_ui/features/modals/profile/mod.rs"),
        include_str!("../src/bin_ui/features/modals/profile/avatar_edit.rs"),
        include_str!("../src/bin_ui/features/modals/profile/navigation.rs"),
        include_str!("../src/bin_ui/features/modals/profile/open.rs"),
        include_str!("../src/bin_ui/features/modals/profile/relationship.rs"),
        include_str!("../src/bin_ui/features/modals/profile/safety.rs"),
        include_str!("../src/bin_ui/features/modals/profile/share_link.rs"),
        include_str!("../src/bin_ui/features/modals/profile/shared.rs"),
    );
    assert!(profile.contains("avatar_edit::wire(window, ui_ctx)"));
    let src = include_str!("../src/bin_ui/features/modals/profile/avatar_edit.rs");
    let pick = src.find(".on_edit_profile_change_avatar(").unwrap();
    let save = src.find(".on_edit_profile_save(").unwrap();
    let pick_body = &src[pick..save];
    assert!(pick_body.contains("finish_picker"));
    assert!(
        !pick_body.contains(".set_avatar_bytes("),
        "Cancel must not persist a selection"
    );
    let save_body = &src[save..src.find("#[cfg(test)]").unwrap()];
    assert!(save_body.contains("save_own_profile_in_session"));
    assert!(save_body.contains("request.alive.clone()") && save_body.contains("finish_save"));
}

// ============================================================================
// F-UI-1 (RESOLVED for name/description): the channel-settings modal now has a
// working Save. Was fully dead — the modal declared `save-settings` but NEVER
// invoked it, and the name/description Inputs' `edited()` handlers were empty
// stubs (`// Will be saved on explicit save action`), so editing persisted
// nothing. The Rust `on_channel_settings_save` handler existed and reached
// `update_channel` all along; only the Slint wire was cut.
//
//  Draft round-trip: the editable draft properties exist + bind (the Inputs
//    write here, Save reads them).
//  L1 (DYNAMIC): `on_channel_settings_save` runs the real handler without
//    panicking (offline it early-returns on the empty channel-id).
//  L2 (STATIC, Rust): the handler calls `update_channel` (real persistence,
//    proven end-to-end by validated.rs::v30 rename propagation).
//  L2 (STATIC, Slint): the Save button INVOKES `save-settings` with the drafts
//    and both Inputs WRITE the drafts on edit — the exact wire that was dead.
// ============================================================================
#[test]
fn channel_settings_save_reaches_core_and_drafts_are_wired() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::modals::wire_channel_settings(&w, &client);

    // Draft properties exist and round-trip (Inputs write here; Save reads).
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_name_draft("Renamed Channel".into());
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_description_draft("New description".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_name_draft()
            .as_str(),
        "Renamed Channel"
    );
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_description_draft()
            .as_str(),
        "New description"
    );

    // L1 dynamic: the save callback runs the real handler without panicking.
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_save(
            w.global::<chatter_ui::ModalHostState>()
                .get_channel_settings_name_draft(),
            w.global::<chatter_ui::ModalHostState>()
                .get_channel_settings_description_draft(),
        );

    // L2 static (Rust): the handler reaches ChatterClient::update_channel.
    let src = concat!(
        include_str!("../src/bin_ui/features/modals/channel_settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/actions.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/invites.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/moderation.rs"),
    );
    let idx = src
        .find("on_channel_settings_save")
        .expect("save handler present");
    assert!(
        src[idx..].contains(".update_channel("),
        "the save handler must call ChatterClient::update_channel (was Slint-only / dead)"
    );

    // L2 static (Slint): the Save button invokes save-settings with the drafts,
    // and both Inputs write the drafts on edit (was an empty stub + no button).
    let slint_src = include_str!("../../../ui/modals/channel_settings.slint");
    assert!(
        slint_src.contains("root.save-settings(root.channel-name-draft"),
        "the Save button must invoke save-settings with the name/description drafts"
    );
    // Two-way bound since 3cf2b504 (text-edit fixes): every edit writes the draft.
    assert!(
        slint_src.contains("text <=> root.channel-name-draft;"),
        "the name Input must write its draft on edit (was an empty stub)"
    );
    assert!(
        slint_src.contains("text <=> root.channel-description-draft;"),
        "the description Input must write its draft on edit (was an empty stub)"
    );
}

// Sign-out must not leave a full-screen media layer (image viewer, video
// player, code or PDF preview) open: those overlays are gated only by their own
// visible flags, so they would sit above the login screen and the next
// account's first screen, and their decrypted bytes would stay in RAM.
#[test]
fn sign_out_closes_media_overlays_and_drops_their_content() {
    use chatter_ui::bin_ui::{features::chat_actions, preview_state};
    let w = boot();
    let pane = w.global::<chatter_ui::ChatPane>();
    pane.set_image_viewer_visible(true);
    pane.set_image_viewer_filename("old-account.png".into());
    pane.set_media_viewer_attachment_id("attachment-of-old-account".into());
    let thumbnail = slint::Image::from_rgba8(slint::SharedPixelBuffer::new(8, 8));
    pane.set_media_viewer_previous_thumbnail(thumbnail.clone());
    pane.set_media_viewer_next_thumbnail(thumbnail);
    pane.set_media_viewer_has_next(true);
    pane.set_video_player_visible(true);
    pane.set_video_player_filename("old-account.mp4".into());
    pane.set_code_preview_visible(true);
    pane.set_code_preview_plain_text("fn old_account() {}".into());
    pane.set_pdf_preview_visible(true);
    pane.set_pdf_preview_filename("old-account.pdf".into());
    preview_state::set_code_preview_content("a.rs".into(), b"secret code".to_vec());
    preview_state::set_pdf_preview_content("a.pdf".into(), b"secret pdf".to_vec());

    chat_actions::close_media_overlays(&w);

    assert!(!pane.get_image_viewer_visible());
    assert!(!pane.get_video_player_visible());
    assert!(!pane.get_code_preview_visible());
    assert!(!pane.get_pdf_preview_visible());
    assert!(pane.get_image_viewer_filename().is_empty());
    assert!(pane.get_media_viewer_attachment_id().is_empty());
    assert_eq!(pane.get_media_viewer_previous_thumbnail().size().width, 0);
    assert_eq!(pane.get_media_viewer_next_thumbnail().size().width, 0);
    assert!(!pane.get_media_viewer_has_next());
    assert!(pane.get_video_player_filename().is_empty());
    assert!(pane.get_code_preview_plain_text().is_empty());
    assert!(pane.get_pdf_preview_filename().is_empty());
    assert!(preview_state::get_code_preview_content().is_none());
    assert!(preview_state::get_pdf_preview_content().is_none());
}

// Every path that ends the signed-in UI must invoke the shared session reset:
// expiry or revocation (`session_ended`), the Settings sign-out, and account deletion.
#[test]
fn every_sign_out_path_closes_media_overlays() {
    let logout = include_str!("../src/bin_ui/features/auth/logout.rs");
    let clear_fn = logout
        .find("pub(crate) fn clear_session_ui(")
        .expect("shared clear_session_ui helper");
    let clear_end = clear_fn
        + logout[clear_fn..]
            .find("\npub fn wire_logout(")
            .expect("end of clear_session_ui");
    let clear_body = &logout[clear_fn..clear_end];
    for required in [
        "abort_session_event_subscribers()",
        "decode_cache::on_logout()",
        "composer::reset_session(w, ui_ctx)",
        "chat_actions::close_media_overlays(w)",
        "clear_channel_settings_session(w)",
    ] {
        assert!(
            clear_body.contains(required),
            "clear_session_ui must call {required}"
        );
    }

    let ended = logout
        .find("if !state.session_ended")
        .expect("session-ended branch");
    let ended_end = ended + logout[ended..].find("login_error").expect("end of branch");
    assert!(
        logout[ended..ended_end].contains("clear_session_ui(&w, &client)"),
        "session end must invoke clear_session_ui before showing login"
    );
    let manual = logout
        .find(".on_settings_logout(")
        .expect("settings sign-out handler");
    assert!(
        logout[manual..].contains("clear_session_ui(&w, &ui_ctx)"),
        "Settings sign-out must invoke clear_session_ui"
    );
    let account = include_str!("../src/bin_ui/features/modals/settings/account.rs");
    let deleted = account
        .find("match ui_ctx.delete_account(")
        .expect("account deletion handler");
    assert!(
        account[deleted..].contains("abort_session_event_subscribers()"),
        "account deletion must abort session EventBus subscribers"
    );
    assert!(
        account[deleted..].contains("decode_cache::on_logout()"),
        "account deletion must wipe decode cache"
    );
    assert!(
        account[deleted..].contains("clear_session_ui(&w, &ui_ctx)"),
        "account deletion must invoke clear_session_ui"
    );
}

#[test]
fn leaving_main_view_clears_activity_connection_notices_and_overlays() {
    let w = boot();
    w.set_current_view("main".into());
    settle_view_handoff();

    let activity = w.global::<chatter_ui::ActivityUi>();
    activity.set_offline(true);
    activity.set_restored(true);
    w.global::<chatter_ui::SearchPane>()
        .set_unified_search_open(true);
    w.global::<chatter_ui::ChatPane>()
        .set_link_confirm_url("https://example.invalid".into());
    w.global::<chatter_ui::ChatPane>()
        .set_call_confirm_open(true);
    w.global::<chatter_ui::ChatPane>()
        .set_delete_confirm_count(1);
    w.global::<chatter_ui::CallView>()
        .set_device_picker_visible(true);
    w.global::<chatter_ui::CallView>()
        .set_shield_confirmation_open(true);

    w.set_current_view("login".into());
    settle_view_handoff();

    assert!(!activity.get_offline());
    assert!(!activity.get_restored());
    assert!(
        !w.global::<chatter_ui::SearchPane>()
            .get_unified_search_open()
    );
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_link_confirm_url()
            .is_empty()
    );
    assert!(!w.global::<chatter_ui::ChatPane>().get_call_confirm_open());
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_delete_confirm_count(),
        0
    );
    assert!(
        !w.global::<chatter_ui::CallView>()
            .get_device_picker_visible()
    );
    assert!(
        !w.global::<chatter_ui::CallView>()
            .get_shield_confirmation_open()
    );
}

// ============================================================================
// #3b (RESOLVED): the channel-settings modal now has a working ICON picker.
// Was a triple-unwired scoped gap — facade hardcoded icon `None`,
// `upload_channel_icon` had zero UI callers, and the modal had no picker.
//
//  Property round-trip: `channel-settings-icon-path` exists + binds.
//  L1 (DYNAMIC): `on_channel_settings_pick_icon` runs without panicking.
//  L2 (STATIC, Rust): the pick handler stashes the chosen path via
//    `set_channel_settings_icon_path`, and Save uploads only the bytes that
//    guarded picker completion staged (the path property is never re-read).
//  L2 (STATIC, Slint): the modal has a Change-Icon button invoking
//    `pick-channel-icon`. Icon propagation to members proven by validated.rs::v30.
//  L2 (STATIC, core): the facade `ChatterClient::update_channel` routes the
//    icon through `fit_icon_bytes` (≤64KB inline-proto cap), same as creation.
// (The native file dialog itself can't run headless — same as the avatar picker.
//  The parallel dead `upload_channel_icon` CDN path was removed clean-break.)
// ============================================================================
#[test]
fn channel_settings_icon_picker_is_wired() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::modals::wire_channel_settings(&w, &client);

    // The icon-path property exists and round-trips (Save reads it).
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_icon_path("/tmp/some-icon.png".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_icon_path()
            .as_str(),
        "/tmp/some-icon.png"
    );

    // L1 dynamic: the pick callback runs without panicking. Under
    // CHATTER_HEADLESS (set by the harness) FilePicker resolves to "cancelled"
    // rather than opening a real dialog, so this never waits for a human and
    // never pops a window mid-test-run.
    assert!(
        std::env::var_os("CHATTER_HEADLESS").is_some(),
        "the harness must force headless dialogs before invoking a picker"
    );
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_pick_icon();

    // The picker resolved without a selection, so it must not have stashed a
    // path over the one set above.
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_icon_path()
            .as_str(),
        "/tmp/some-icon.png",
        "a headless picker should cancel, not overwrite the stashed path"
    );

    // L2 static (Rust): pick handler stashes the path; Save reads it + uploads.
    let src = concat!(
        include_str!("../src/bin_ui/features/modals/channel_settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/actions.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/invites.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/moderation.rs"),
    );
    let pick_idx = src
        .find("on_channel_settings_pick_icon")
        .expect("pick-icon handler present");
    let finish_idx = src
        .find("fn finish_icon_request(")
        .expect("guarded picker completion helper present");
    assert!(
        src[pick_idx..].contains("finish_icon_request(&w, &ctx, generation, result)")
            && src[finish_idx..pick_idx].contains(".set_channel_settings_icon_path("),
        "the pick handler must route its result through the guarded path-staging helper"
    );
    let save_idx = src
        .find("on_channel_settings_save")
        .expect("save handler present");
    let save_body = &src[save_idx..];
    assert!(
        save_body.contains(".staged.as_ref()")
            && save_body.contains("staged_icon.as_deref()")
            && save_body.contains("save_target_current(&ui_ctx, &opened, session_revision)"),
        "Save must upload only staged picker bytes, and only for the current target"
    );
    assert!(
        !src.contains(".get_channel_settings_icon_path("),
        "Save must not re-read a stale picker cache path from disk"
    );

    // L2 static (Slint): the modal has a Change-Icon button invoking pick-channel-icon.
    let slint_src = include_str!("../../../ui/modals/channel_settings.slint");
    assert!(
        slint_src.contains("root.pick-channel-icon()"),
        "the modal must have a picker affordance invoking pick-channel-icon"
    );

    // L2 static (core): the facade fits oversized icons before the RPC, so a
    // raw camera JPEG picked here can't blow the 64KB inline-proto cap.
    let core_src = include_str!("../../chatter-core/src/client/channels.rs");
    let upd_idx = core_src
        .find("pub async fn update_channel")
        .expect("facade update_channel present");
    assert!(
        core_src[upd_idx..].contains("fit_icon_bytes"),
        "ChatterClient::update_channel must route picked icon bytes through fit_icon_bytes"
    );
}

#[test]
fn thread_reply_actions_focus_and_send_through_the_thread_composer() {
    let panel = include_str!("../../../ui/app_thread_panel.slint");
    let menu = include_str!("../../../ui/app_top_overlays.slint");
    let composer = include_str!("../../../ui/chat/thread_panel.slint");
    let actions = include_str!("../src/bin_ui/features/chat_actions/message_actions.rs");
    let thread = include_str!("../src/bin_ui/features/thread.rs");
    let core = include_str!("../../chatter-core/src/client/composer/mod.rs");

    assert!(panel.contains("ChatPane.thread-reply-clicked(sender-id, timestamp-ns)"));
    assert!(menu.contains(
        "if root.context-menu-from-thread && !ChatPane.thread-pinned-mode {
                ChatPane.thread-reply-clicked"
    ));
    assert!(actions.contains("pane.on_reply_clicked(reply_handler(false))"));
    assert!(actions.contains("pane.on_thread_reply_clicked(reply_handler(true))"));
    assert!(composer.contains("changed reply-focus-serial => { composer.focus-reply-input(); }"));
    assert!(panel.contains("reply-focus-serial: ChatPane.thread-reply-focus-serial"));
    assert!(panel.contains("return ChatPane.send-thread-reply(text)"));
    assert!(thread.contains("begin_thread_composer_send(root, text)"));
    assert!(thread.contains("send_thread_composer_message(&send, root)"));
    assert!(core.contains("let reply = self.thread_draft_reply(&root);"));
    assert!(core.contains("let quote = thread_quote_intent(send.reply.as_ref())?;"));
    assert!(squash(core).contains("Some(&root), vec![], false, if index == 0 { quote.as_ref() }"));
}

// ============================================================================
// THREAD REPLY (RESOLVED): you can now START a thread from any message.
//
// Was: the only thread entry was the "N replies" badge rendered
// `if reply-count > 0`, so a message with zero replies had NO way to open a
// thread — the send-into-thread handler + panel existed but were unreachable
// (reported: "channel reply works but no option to reply in thread").
//
//  L1 (DYNAMIC): `on_thread_clicked` runs the real handler without panicking
//    (offline it warns "no active channel" and returns).
//  L2 (STATIC, Rust): the handler opens the thread (`open_thread` +
//    `load_thread_data`) — proven to persist/round-trip by validated.rs::v44.
//  L2 (STATIC, Slint): a "Reply in thread" button lives in the message hover
//    action row (NOT gated behind reply-count>0) and fires thread-clicked.
// ============================================================================
#[test]
fn message_reply_in_thread_button_is_wired() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::chat_actions::wire(&w, &client);

    // L1 dynamic: firing the thread callback runs the real handler (offline:
    // no active channel → warns + returns), no panic.
    w.global::<chatter_ui::ChatPane>()
        .invoke_thread_clicked("00000000-0000-0000-0000-000000000000".into());

    // L2 static (Rust): the handler opens a thread (state + panel load).
    let src = include_str!("../src/bin_ui/features/chat_actions/message_actions.rs");
    let idx = src
        .find("on_thread_clicked")
        .expect("thread handler present");
    assert!(
        src[idx..].contains(".open_thread(") && src[idx..].contains("load_thread_data"),
        "the thread handler must open the thread state + load the thread panel"
    );

    // L2 static (Slint): a "Reply in thread" affordance exists in the message
    // action row (so ANY message can start a thread), firing thread-clicked.
    let slint_src = include_str!("../../../ui/chat/message_actions.slint");
    let item_src = include_str!("../../../ui/chat/message_item.slint");
    let marker = "if root.can-thread: thread-btn := IconAction {";
    let start = slint_src
        .find(marker)
        .expect("Reply-in-thread hover action");
    let thread_action = block_around(slint_src, start + marker.len(), 1);
    assert!(
        thread_action.contains(r#"label: @tr("Reply in thread");"#)
            && item_src.contains("if root.is-hovered && !root.selection-mode: MessageActions {")
            && item_src.contains("thread-clicked(a0) => { root.thread-clicked(a0); }"),
        "the message hover actions must include a Reply-in-thread button so a \
         message with zero replies can still START a thread"
    );
    let icon_action = include_str!("../../../ui/components/icon_action.slint");
    assert!(icon_action.contains("accessible-label: root.label;"));
    assert!(
        icon_action
            .contains("accessible-action-default => { if root.enabled { root.clicked(); } }")
    );
    assert!(
        squash(thread_action).contains("clicked => { root.thread-clicked(root.message-id);"),
        "the Reply-in-thread button must fire thread-clicked with the message id"
    );
}

// ============================================================================
// Reactions / edits / pins — the MESSAGE ACTION wires reach core.
//
// Core round-trip proven by validated.rs::v45 (channel) + v46 (DM). This proves
// the UI side: the emoji picker, the composer edit, and the pin action are
// wired to the ConversationHandle methods (not Slint-only no-ops).
//
//  L1 (DYNAMIC): each callback runs its real handler without panicking
//    (offline: no active conversation, the spawned task logs + returns).
//  L2 (STATIC, Rust): reaction -> toggle_reaction, edit -> send_edit,
//    pin -> send_pin.
//  L2 (STATIC, Slint): the picker invokes reaction-selected, the composer
//    invokes send-edit, the message actions invoke edit-message + pin-message.
// ============================================================================
#[test]
fn message_react_edit_pin_actions_are_wired() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::chat::wire(&w, &client);

    // L1 dynamic: the four action callbacks run their real handlers, no panic.
    w.global::<chatter_ui::ChatPane>().invoke_reaction_selected(
        "s".into(),
        "1".into(),
        "m".into(),
        "\u{1F44D}".into(),
    );
    w.global::<chatter_ui::ChatPane>()
        .invoke_edit_message("s".into(), "1".into());
    w.global::<chatter_ui::ChatPane>()
        .invoke_send_edit("s|1".into(), "edited".into());
    w.global::<chatter_ui::ChatPane>()
        .invoke_pin_message("s".into(), "1".into());

    // L2 static (Rust): each handler reaches the ConversationHandle core method.
    let react_src = include_str!("../src/bin_ui/features/chat/reactions.rs");
    let ri = react_src
        .find("on_reaction_selected")
        .expect("reaction handler present");
    assert!(
        react_src[ri..].contains("selection_queue\n                .send(ReactionIntent {")
            && react_src.contains("consume_fifo(intents,")
            && react_src[..ri].contains(".toggle_reaction_for_scope("),
        "the reaction picker must enqueue its scoped intent for the FIFO core consumer"
    );

    let edit_src = include_str!("../src/bin_ui/features/chat/edit.rs");
    let ei = edit_src
        .find("on_send_edit")
        .expect("send-edit handler present");
    assert!(
        edit_src[ei..].contains(".send_edit("),
        "the composer edit must call ConversationHandle::send_edit"
    );

    let pin_src = include_str!("../src/bin_ui/features/chat/pin.rs");
    let pi = pin_src.find("on_pin_message").expect("pin handler present");
    assert!(
        pin_src[pi..].contains(".send_pin("),
        "the pin action must call ConversationHandle::send_pin"
    );

    // L2 static (Slint): the affordances actually invoke the callbacks.
    let picker = include_str!("../../../ui/chat/reaction_picker.slint");
    assert!(
        picker.contains("root.reaction-selected("),
        "the reaction picker must invoke reaction-selected"
    );
    let composer = include_str!("../../../ui/chat/message_composer.slint");
    assert!(
        composer.contains("root.send-edit("),
        "the composer must invoke send-edit when editing"
    );
    let app = include_str!("../../../ui/app_top_overlays.slint");
    assert!(
        app.contains("ChatPane.edit-message(") && app.contains("ChatPane.pin-message("),
        "the message actions must invoke edit-message and pin-message"
    );
}

// ============================================================================
// DEVICE-LINK WIRES — new-device page (ui/pages/link_device.slint) and the
// primary-side approve modal (ui/modals/link_device_approve.slint). Offline:
// the start callback's synchronous half (active/status flip), cancel routing,
// and the paste→core parse round-trip (`prepare_link_from_url`) need no server.
// The full linking round-trip against the live stack is proven server-side by
// validated.rs V8/V9/V11 and tests/integration_provisioning.rs.
// ============================================================================

#[test]
fn link_device_copy_preserves_verification_code() {
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::init_rt_handle(rt.handle().clone());
    chatter_ui::bin_ui::features::auth::link_device::wire_link_device(&w, &client);
    w.set_current_view("link-device".into());
    let status = "Verification code: 123456\nCheck your other device shows the same code, then approve there.";
    let url = "chatter://link?uuid=offline-test";
    w.global::<chatter_ui::AuthFlow>()
        .set_link_device_status(status.into());
    w.global::<chatter_ui::AuthFlow>()
        .set_link_device_url(url.into());
    w.global::<chatter_ui::AuthFlow>().invoke_link_device_copy();
    assert_eq!(
        w.global::<chatter_ui::AuthFlow>()
            .get_link_device_status()
            .as_str(),
        status
    );
    assert_eq!(
        chatter_ui::platform::clipboard::test_clipboard_text().as_deref(),
        Some(url)
    );
    assert_eq!(w.get_toast_message().as_str(), "Link copied to clipboard.");
}

#[test]
fn link_device_page_start_and_cancel_are_wired() {
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::init_rt_handle(rt.handle().clone());
    chatter_ui::bin_ui::features::auth::link_device::wire_link_device(&w, &client);

    // Negative control: nothing active before the callback fires.
    assert!(
        !w.global::<chatter_ui::AuthFlow>().get_link_device_active(),
        "precondition: link flow inactive"
    );

    // The "Generate QR" button fires start → the handler must flip the bound
    // state synchronously (QR generation itself continues async and offline
    // will error later — the wire is what's under test here).
    w.global::<chatter_ui::AuthFlow>()
        .invoke_link_device_start();
    assert!(
        w.global::<chatter_ui::AuthFlow>().get_link_device_active(),
        "start did NOT reach the handler (dead wire)"
    );
    assert_eq!(
        w.global::<chatter_ui::AuthFlow>()
            .get_link_device_status()
            .as_str(),
        "Generating QR code…"
    );

    // Cancel routes back to login.
    w.set_current_view("link-device".into());
    w.global::<chatter_ui::AuthFlow>()
        .invoke_link_device_cancel();
    assert_eq!(
        w.get_current_view().as_str(),
        "login",
        "cancel did not route back to login"
    );
}

// ============================================================================
// Remote assistant visibility requires explicit cloud opt-in.
#[cfg(feature = "jarvis")]
#[test]
fn sidebar_injects_ai_channel_and_never_autoselects_it() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().to_string_lossy().to_string();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(data_dir.clone())
        .build()
        .expect("offline ChatterClient::build");

    // Default-off: a fresh install shows no AI channel at all.
    assert!(
        client.sidebar_channels().is_empty(),
        "a fresh profile has not opted into remote AI"
    );

    client
        .set_ai_silo_preference(chatter_core::ai_policy::channel_ai::SiloPreference::PreferCloud)
        .expect("remote consent is a settings write, not a network call");

    // The explicit remote preference survives a restart.
    drop(client);
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(data_dir)
        .build()
        .expect("offline ChatterClient::build (restart)");

    let channels = client.sidebar_channels();
    assert!(
        !channels.is_empty(),
        "AI channel missing from sidebar after remote consent"
    );
    let first = &channels[0];
    assert!(
        chatter_core::client::is_jarvis_channel(&first.id),
        "first sidebar channel must be the AI channel, got {:?}",
        first.id
    );
    assert_eq!(first.name, chatter_core::client::JARVIS_CHANNEL_NAME);

    // Never auto-selected on load.
    assert!(
        client.first_selectable_channel_id().is_none(),
        "the AI channel must be excluded from auto-select"
    );
}

/// Selecting the AI channel routes to the Jarvis loader (not the network
/// channel loader), and sending in it routes to Jarvis (not send_message_ui).
#[cfg(feature = "jarvis")]
#[test]
fn ai_channel_select_and_send_are_wired_to_jarvis() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::chat::wire(&w, &client);

    // L1 dynamic: with the AI channel active, firing `send` runs the intercept
    // (spawns the Jarvis task; offline it errors later — the WIRE is under test).
    let nil: chatter_core::domain::ids::ChannelId = uuid::Uuid::nil().into();
    client.prepare_channel_selection(nil);
    client.select_conversation(chatter_core::state::ActiveConversation::Channel(nil));
    w.global::<chatter_ui::ChatPane>()
        .invoke_send("hello jarvis".into());

    // L2 static (Rust): the send handler branches on the AI channel BEFORE the
    // network pipeline and routes to the Jarvis channel handler.
    let send_src = include_str!("../src/bin_ui/features/chat/send_message.rs");
    let idx = send_src
        .find("is_jarvis_channel")
        .expect("send must branch on the AI channel");
    assert!(
        send_src[idx..].contains("handle_jarvis_channel_send"),
        "AI-channel sends must route to handle_jarvis_channel_send, not send_message_ui"
    );
    assert!(
        idx < send_src.find("send_message_ui").unwrap(),
        "the AI-channel branch must come before the network send"
    );

    // L2 static (Rust): channel selection branches to the Jarvis history loader.
    let sel_src = include_str!("../src/bin_ui/features/chat/open/channel.rs");
    let sidx = sel_src
        .find("is_jarvis_channel_str")
        .expect("selection must branch on the AI channel");
    assert!(
        sel_src[sidx..].contains("load_jarvis_channel_into_ui"),
        "selecting the AI channel must load Jarvis history, not the network channel loader"
    );

    // L2 static (Slint): Ctrl+J opens the channel (the old sidebar Jarvis
    // button is deleted — the channel-list row is the entry point).
    let app_src = include_str!("../../../ui/app_shortcuts.slint");
    assert!(
        app_src.contains(r#"SidebarPane.channel-selected("00000000-0000-0000-0000-000000000000")"#),
        "Ctrl+J must open the AI channel"
    );
    // The floating panel is gone.
    assert!(
        !app_src.contains("JarvisPanel"),
        "the Jarvis floating panel must stay deleted"
    );

    // The spawned Jarvis task parks on invoke_from_event_loop (this harness
    // never pumps the loop), so a plain Runtime::drop would hang waiting for
    // it. Shut down without waiting — production has a real event loop.
    drop(_guard);
    rt.shutdown_background();
}

/// Remote settings remain wired after removing model-management controls.
#[cfg(feature = "jarvis")]
#[test]
fn settings_remote_ai_section_is_wired_to_core() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .unwrap();
    let w = MainWindow::new().unwrap();
    chatter_ui::bin_ui::features::modals::settings::wire_settings_callbacks(&w, &client);
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_ai_prefer_cloud_changed(true);
    assert!(client.remote_ai_enabled());
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_mode_changed("server-broker".into());
    assert_eq!(
        client.cloud_ai_settings().mode,
        chatter_core::cloud_ai::CloudMode::ServerBroker
    );
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_ai_prefer_cloud_changed(false);
    assert!(!client.remote_ai_enabled());
    drop(w);
    drop(client);
    drop(_guard);
    rt.shutdown_background();
}

/// Memory browser: callbacks reach the real handlers, which reach the Jarvis
/// memory façade; the settings entry + modal routing exist in Slint.
#[cfg(feature = "jarvis")]
#[test]
fn jarvis_memory_browser_is_wired() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::jarvis::memory_view::wire(&w, &client);

    // L1 dynamic: both callbacks run their real handlers without panicking
    // (offline: empty facts/entities; the refresh task queues a UI update).
    w.global::<chatter_ui::JarvisPane>()
        .invoke_jarvis_memory_refresh();
    w.global::<chatter_ui::JarvisPane>()
        .invoke_jarvis_memory_select_entity("nonexistent-entity".into());

    // L2 static (Rust): handlers reach the memory façade.
    let src = include_str!("../src/bin_ui/features/jarvis/memory_view.rs");
    for needle in [
        "jarvis_memory_facts",
        "jarvis_top_entities",
        "jarvis_entity_connections",
    ] {
        assert!(
            src.contains(needle),
            "memory_view.rs must call ChatterClient::{needle}"
        );
    }

    // L2 static (Slint): settings entry opens the modal; modal is routed.
    let settings_src = include_str!("../../../ui/settings/settings_screen.slint");
    assert!(
        settings_src.contains("root.ai-open-memory()"),
        "settings must retain assistant-memory access"
    );
    let app_src = include_str!("../../../ui/app_secondary_modals.slint");
    assert!(
        app_src.contains(r#"if root.is-presented("jarvis-memory"): JarvisMemoryModal"#),
        "app must route active-modal='jarvis-memory' to the modal"
    );
    assert!(
        app_src.contains("JarvisPane.jarvis-memory-select-entity(id)"),
        "modal entity clicks must reach the Rust handler"
    );
    rt.shutdown_background();
}

#[test]
fn link_approve_paste_reaches_core_parser() {
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::init_rt_handle(rt.handle().clone());
    chatter_ui::bin_ui::features::modals::link_approve::wire(&w, &client);

    // Positive control: pre-set the preview flag so a dead wire cannot pass —
    // only the real handler resets it.
    w.global::<chatter_ui::AuthFlow>()
        .set_link_approve_preview_ready(true);

    // Garbage (>16 chars, per the handler's error threshold) → core's
    // prepare_link_from_url must reject; the handler resets the preview and
    // surfaces the parse error.
    w.global::<chatter_ui::AuthFlow>()
        .invoke_link_approve_paste_changed("chatter://not-a-real-provisioning-url".into());
    assert!(
        !w.global::<chatter_ui::AuthFlow>()
            .get_link_approve_preview_ready(),
        "paste did NOT reach the core parser (dead wire)"
    );
    assert!(
        !w.global::<chatter_ui::AuthFlow>()
            .get_link_approve_error()
            .is_empty(),
        "parse error was not surfaced"
    );

    // Clearing the box resets the error — the documented empty-string branch.
    w.global::<chatter_ui::AuthFlow>()
        .invoke_link_approve_paste_changed("".into());
    assert!(
        w.global::<chatter_ui::AuthFlow>()
            .get_link_approve_error()
            .is_empty(),
        "clearing input did not clear error"
    );
}

// ============================================================================
// CLOUD AI SETTINGS — proves the three cloud-AI affordances reach core.
//
// These matter more than a typical toggle: they decide whether prompt text
// leaves the device, and to whom. A dead wire here means the user thinks they
// turned cloud AI off when they did not.
// ============================================================================

#[test]
fn settings_ai_prefer_cloud_toggle_reaches_core() {
    use chatter_core::ai_policy::channel_ai::SiloPreference;

    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();

    // Local-only until the user says otherwise: a default of PreferCloud would
    // send prompts off-device for someone who never asked.
    assert_eq!(
        client.ai_silo_preference(),
        SiloPreference::LocalOnly,
        "precondition: cloud must be opt-in"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_ai_prefer_cloud_changed(true);
    assert_eq!(
        client.ai_silo_preference(),
        SiloPreference::PreferCloud,
        "prefer-cloud toggle did NOT reach core (dead/stub wire)"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_ai_prefer_cloud_changed(false);
    assert_eq!(
        client.ai_silo_preference(),
        SiloPreference::LocalOnly,
        "toggle did not flip back to local-only"
    );
}

#[test]
fn settings_cloud_ai_mode_reaches_core() {
    use chatter_core::cloud_ai::CloudMode;

    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();

    assert_eq!(
        client.cloud_ai_settings().mode,
        CloudMode::DirectAnthropic,
        "precondition: bring-your-own-key is the default"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_mode_changed("server-broker".into());
    assert_eq!(
        client.cloud_ai_settings().mode,
        CloudMode::ServerBroker,
        "'Buy tokens' did NOT reach core (dead/stub wire)"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_mode_changed("direct-anthropic".into());
    assert_eq!(
        client.cloud_ai_settings().mode,
        CloudMode::DirectAnthropic,
        "'My API key' did not switch the mode back"
    );
}

#[test]
fn settings_cloud_ai_mode_ignores_an_unknown_value() {
    use chatter_core::cloud_ai::CloudMode;

    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_mode_changed("not-a-mode".into());

    // Must not fall through to some default - an unparseable mode leaves the
    // stored setting exactly as it was.
    assert_eq!(client.cloud_ai_settings().mode, CloudMode::DirectAnthropic);
}

#[test]
fn settings_cloud_ai_api_key_reaches_core_and_blank_clears_it() {
    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();

    assert!(
        !client.cloud_ai_settings().is_available(),
        "precondition: no key configured"
    );

    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_api_key_changed("sk-ant-test-key".into());
    let saved = client.cloud_ai_settings();
    assert!(
        saved.is_available(),
        "API key input did NOT reach core (dead/stub wire)"
    );
    assert_eq!(saved.api_key.as_deref(), Some("sk-ant-test-key"));

    // Blank clears rather than storing an empty key that would 401 forever.
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_api_key_changed("   ".into());
    assert!(
        !client.cloud_ai_settings().is_available(),
        "blank key did not clear the stored key"
    );
}

/// The UI records a *preference*; policy still decides. Toggling cloud on must
/// not make a DM resolve to the cloud silo.
#[test]
fn cloud_preference_does_not_override_the_dm_policy() {
    use chatter_core::ai_policy::channel_ai::Resolved;
    use chatter_core::ai_policy::policy::Silo;
    use chatter_core::domain::message::ConversationType;

    require_element_queries();
    let (_rt, _tmp, client, w) = wired_offline();

    // User asks for cloud everywhere and configures a key.
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_ai_prefer_cloud_changed(true);
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_cloud_ai_api_key_changed("sk-ant-test-key".into());
    client.set_ai_enabled_for("dm-1", true).expect("enable");
    client.set_ai_enabled_for("chan-1", true).expect("enable");

    // The policy clamps a DM to the local silo; with the local runtime
    // removed (badf7e8a) that resolves Off — never to the cloud.
    assert_eq!(
        client.resolve_ai_for("dm-1", &ConversationType::ServerDm, false),
        Resolved::Off,
        "a DM resolved to the cloud silo despite the policy clamp"
    );
    assert_eq!(
        client.resolve_ai_for("chan-1", &ConversationType::Channel, false),
        Resolved::Use(Silo::Cloud),
        "a channel should honour the cloud preference"
    );
    assert_eq!(
        client.resolve_ai_for("chan-1", &ConversationType::Channel, true),
        Resolved::Off,
        "mesh-delivered traffic must get no AI at all"
    );
}

/// The per-conversation AI switch must actually gate a Jarvis turn, not just
/// sit in settings. Before this, `conv.ai.enabled.<id>` was written by the UI
/// and never read at ask time — a channel with AI off would still answer.
#[cfg(feature = "jarvis")]
#[test]
fn jarvis_ask_is_gated_by_the_per_conversation_switch() {
    use chatter_core::domain::jarvis::JarvisContext;
    use chatter_core::testing::services::jarvis::JarvisError;

    require_element_queries();
    let (rt, _tmp, client, _w) = wired_offline();
    let _runtime = rt.enter();

    let channel = chatter_core::domain::ids::ChannelId::new();
    let ctx = JarvisContext::channel(channel.clone());

    // Off by default: refuse, and say *why* in a way the user can act on.
    let err = rt
        .block_on(client.jarvis_ask(&ctx, "hello", None))
        .expect_err("AI answered in a channel where it was never enabled");
    assert!(
        matches!(err, JarvisError::NotEnabledHere),
        "expected NotEnabledHere, got {err:?}"
    );

    // Per-conversation consent cannot enable a remote provider by itself.
    client
        .set_ai_enabled_for(&channel.to_string(), true)
        .unwrap();
    assert!(matches!(
        rt.block_on(client.jarvis_ask(&ctx, "hello", None)),
        Err(JarvisError::NotEnabledHere)
    ));
    client
        .set_ai_silo_preference(chatter_core::ai_policy::channel_ai::SiloPreference::PreferCloud)
        .unwrap();
    client
        .set_cloud_ai_mode(chatter_core::cloud_ai::CloudMode::ServerBroker)
        .unwrap();
    // Both gates now pass. No owner is signed in, so fail before any network call.
    assert!(matches!(
        rt.block_on(client.jarvis_ask(&ctx, "hello", None)),
        Err(JarvisError::NotPermitted(_))
    ));
}

/// The dedicated AI channel is exempt — requiring it to be switched on would
/// be circular, since it exists only to talk to the model.
#[cfg(feature = "jarvis")]
#[test]
fn the_dedicated_ai_channel_needs_no_opt_in() {
    use chatter_core::client::jarvis_channel_id;
    use chatter_core::domain::jarvis::JarvisContext;
    use chatter_core::testing::services::jarvis::JarvisError;

    require_element_queries();
    let (rt, _tmp, client, _w) = wired_offline();

    let ctx = JarvisContext::channel(jarvis_channel_id());
    match rt.block_on(client.jarvis_ask(&ctx, "hello", None)) {
        Err(JarvisError::NotEnabledHere) => {
            panic!("the AI channel demanded an opt-in to use AI")
        }
        _ => {}
    }
}

/// The per-channel AI toggle in channel settings must reach core — otherwise
/// "addable to any channel" has settings but no affordance.
#[test]
fn channel_settings_ai_toggle_reaches_core() {
    require_element_queries();
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");

    // The AI toggle lives in the channel-settings modal, so wire that handler
    // set rather than the settings-screen one.
    chatter_ui::bin_ui::features::modals::wire_channel_settings(&w, &client);

    let channel = chatter_core::domain::ids::ChannelId::new();
    let channel_id = channel.to_string();

    // The handler reads the open channel from this property, exactly as the
    // mute toggle does.
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_id(channel_id.clone().into());

    assert!(
        !client.ai_enabled_for(&channel_id),
        "precondition: AI is off in a channel until switched on"
    );

    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_toggle_ai(true);
    rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !client.ai_enabled_for(&channel_id) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("channel AI enable was not persisted");
    });

    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_toggle_ai(false);
    rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while client.ai_enabled_for(&channel_id) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("channel AI disable was not persisted");
    });
}

/// A public channel must not claim end-to-end encryption.
///
/// Public channels are plaintext by design — the server creates them with
/// `Encrypted:false` and this client ships cleartext to them on purpose. The
/// message-list privacy line used to fall through to "Messages are end-to-end
/// encrypted" for everything that was not a mesh room or geohash cell, so a
/// world-readable channel was labelled private.
///
/// Static rather than dynamic: the privacy line lives inside the message list,
/// which is not instantiated in the headless harness (a dynamic
/// `ElementHandle` query finds no Text and would pass vacuously — verified).
/// This mirrors the "L2 static" checks used elsewhere in this file.
#[test]
fn public_channels_do_not_claim_end_to_end_encryption() {
    let src = include_str!("../../../ui/chat/chat_layout.slint");

    let binding = src
        .split("privacy-line:")
        .nth(1)
        .expect("privacy-line binding present in chat_layout.slint");
    // Only look at the ternary chain, not the rest of the file.
    let binding = &binding[..binding.find(';').expect("privacy-line binding terminated")];

    assert!(
        binding.contains(
            "root.conversation-kind == ConversationKind.channel && !root.private-channel"
        ),
        "the privacy line does not branch on a public channel, so a plaintext \
         public channel is labelled end-to-end encrypted: {binding}"
    );

    // The warning styling (globe + amber) must follow the same rule, or the
    // text says public while the icon says locked.
    let broadcast = src
        .split("public-broadcast:")
        .nth(1)
        .expect("public-broadcast binding present");
    let broadcast = &broadcast[..broadcast.find(';').expect("public-broadcast terminated")];
    assert!(
        broadcast.contains(
            "root.conversation-kind == ConversationKind.channel && !root.private-channel"
        ),
        "public-broadcast does not include public channels, so the lock icon \
         contradicts the privacy text: {broadcast}"
    );
}

// USERNAME LINK (L6) — share-link modal wire.
//
// The full create→upload→resolve loop needs the live server (validated.rs
// V48). Offline, this proves the modal wiring at two layers, and NAMES which:
//
//  L1 (DYNAMIC, MainWindow boundary): the generate/reset/copy callbacks are
//     declared, wired by the REAL `wire_profile_actions`, and safe to invoke;
//     and the share-link display properties round-trip through the window
//     (a property nothing binds would read back empty).
//
//  L2 (STATIC, reaches-core): the production handlers wire generate/reset to
//     `create_username_link` (core) and the Slint modal fires the callbacks
//     from the self-view section.
// ============================================================================
#[test]
fn profile_share_username_link_is_wired() {
    // ---- L1: callbacks wired + property aliases live ------------------------
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::bin_ui::features::modals::profile::wire_profile_actions(&w, &client);
    let _guard = rt.enter();

    // Property alias liveness: set through MainWindow, read back.
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_share_link("chatter://u/test-id#AAAA".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_profile_share_link()
            .as_str(),
        "chatter://u/test-id#AAAA",
        "profile-share-link does not round-trip on the window"
    );
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_share_status("status-probe".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_profile_share_status()
            .as_str(),
        "status-probe"
    );

    // The three wires must run the real handlers without panicking. (Offline +
    // unregistered → the async create resolves to an error surfaced on the
    // loop; we assert the wire runs, like the delete-account test.)
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_generate_share_link();
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_reset_share_link();
    // Copy with a non-empty link set: handler reads the property and sets the
    // "copied" status synchronously on the UI thread — assert THAT hop.
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_share_status("".into());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_copy_share_link();
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_profile_share_status()
            .is_empty(),
        "copy-share-link did NOT run the real handler (status not set)"
    );
    // The copy reached the clipboard writer — the in-memory one of this
    // ui-test-debug build, never the desktop's wl-copy (it daemonizes holding
    // the test's pipe and hung the gate).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while chatter_ui::platform::clipboard::test_clipboard_text().as_deref()
        != Some("chatter://u/test-id#AAAA")
    {
        assert!(
            std::time::Instant::now() < deadline,
            "copy-share-link never wrote the link to the clipboard (got {:?})",
            chatter_ui::platform::clipboard::test_clipboard_text()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // ---- L2: static — handlers reach core; Slint fires the callbacks --------
    let profile_src = concat!(
        include_str!("../src/bin_ui/features/modals/profile/mod.rs"),
        include_str!("../src/bin_ui/features/modals/profile/avatar_edit.rs"),
        include_str!("../src/bin_ui/features/modals/profile/navigation.rs"),
        include_str!("../src/bin_ui/features/modals/profile/open.rs"),
        include_str!("../src/bin_ui/features/modals/profile/relationship.rs"),
        include_str!("../src/bin_ui/features/modals/profile/safety.rs"),
        include_str!("../src/bin_ui/features/modals/profile/share_link.rs"),
        include_str!("../src/bin_ui/features/modals/profile/shared.rs"),
    );
    assert!(
        profile_src.contains("on_profile_generate_share_link")
            && profile_src.contains("on_profile_reset_share_link")
            && profile_src.contains("on_profile_copy_share_link"),
        "profile.rs must register all three share-link handlers"
    );
    assert!(
        profile_src.contains(".create_username_link()"),
        "generate/reset handlers must reach ChatterClient::create_username_link (dead wire otherwise)"
    );
    let modal_src = include_str!("../../../ui/modals/user_profile.slint");
    assert!(
        modal_src.contains("root.generate-share-link()")
            && modal_src.contains("root.copy-share-link()")
            && modal_src.contains("root.reset-share-link()"),
        "user_profile.slint self-view section must fire the share-link callbacks"
    );
}

// PROFILE SHARED CONTENT — the Media/Files/Links/Voice/GIFs/Music drawer.
//
// The categorisation, ordering and paging are proven in core
// (`storage::repositories::shared_content_repo` tests). This pins the UI half,
// and NAMES which layer:
//
//  L1 (DYNAMIC, MainWindow boundary): the four drawer callbacks are declared,
//     wired by the REAL `wire_profile_actions`, and safe to invoke; and the
//     tab/loading properties round-trip through the window (a property
//     nothing binds would read back empty).
//
//  L2 (STATIC, reaches-core): the handlers reach the core façade methods, and
//     the Slint modal fires the callbacks from the tab strip and the grid.
// ============================================================================
#[test]
fn profile_shared_content_drawer_is_wired() {
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::bin_ui::features::modals::profile::wire_profile_actions(&w, &client);
    let _guard = rt.enter();

    // Property alias liveness through MainWindow.
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_shared_tab("photo".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_profile_shared_tab()
            .as_str(),
        "photo",
        "profile-shared-tab does not round-trip on the window"
    );
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_shared_loading(true);
    assert!(
        w.global::<chatter_ui::ModalHostState>()
            .get_profile_shared_loading()
    );
    w.global::<chatter_ui::ModalHostState>()
        .set_profile_last_seen("last seen recently".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_profile_last_seen()
            .as_str(),
        "last seen recently"
    );

    // The wires must run the real handlers without panicking. No profile is
    // open, so each one takes its early-return path — which is exactly the
    // guard being asserted.
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_shared_tab_selected("file".into());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_shared_load_more();
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_open_shared_item("msg-1".into(), "".into(), "photo".into(), "".into());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_profile_toggle_mute();

    // L2: static — handlers reach core; Slint fires the callbacks.
    let profile_src = concat!(
        include_str!("../src/bin_ui/features/modals/profile/mod.rs"),
        include_str!("../src/bin_ui/features/modals/profile/avatar_edit.rs"),
        include_str!("../src/bin_ui/features/modals/profile/navigation.rs"),
        include_str!("../src/bin_ui/features/modals/profile/open.rs"),
        include_str!("../src/bin_ui/features/modals/profile/relationship.rs"),
        include_str!("../src/bin_ui/features/modals/profile/safety.rs"),
        include_str!("../src/bin_ui/features/modals/profile/share_link.rs"),
        include_str!("../src/bin_ui/features/modals/profile/shared.rs"),
    );
    for needle in [
        "on_profile_shared_tab_selected",
        "on_profile_shared_load_more",
        "on_profile_open_shared_item",
        "on_profile_toggle_mute",
        "on_profile_start_call",
    ] {
        assert!(
            profile_src.contains(needle),
            "profile.rs must register {needle}"
        );
    }
    for needle in [
        ".shared_content_tabs_scoped(",
        ".shared_content_page_scoped(",
        ".peer_last_seen(",
        ".mute_conversation(",
    ] {
        assert!(
            profile_src.contains(needle),
            "profile.rs must reach ChatterClient{needle} (dead wire otherwise)"
        );
    }
    let modal_src = include_str!("../../../ui/modals/user_profile.slint");
    assert!(
        // Categories are profile pages since 6a4b8da7: a category row opens one.
        modal_src.contains("root.shared-page-open = true; root.shared-tab-selected(category.id);")
            && modal_src.contains("root.shared-load-more()")
            && modal_src.contains("root.open-shared-item(")
            && modal_src.contains("root.start-call("),
        "user_profile.slint must fire the drawer callbacks from the tab strip and the grid"
    );
    // Full-screen on mobile must reuse ModalContainer's existing support, not
    // a second mechanism.
    assert!(
        modal_src.contains("ModalContainer {")
            && modal_src.contains("full-screen: root.mobile-mode")
            && modal_src.contains("bottom-inset: root.mobile-mode ? 0px : root.bottom-inset;")
            && modal_src.contains(
                "padding-bottom: root.mobile-mode ? root.bottom-inset + Spacing.md : Spacing.none;"
            ),
        "user_profile.slint must go full-screen through ModalContainer"
    );
}

// ============================================================================
// MESSAGE BACKUP (L7) — settings wires.
//
// The full encrypted round-trips are proven against the live stack by
// validated.rs V50 (local file) / V51 (server, PIN). Offline this proves the
// modal wiring at two layers, and NAMES which:
//
//  L1 (DYNAMIC, MainWindow boundary): the status property round-trips on the
//     window, and the two server-mode callbacks are
//     declared, wired by the REAL wire_settings_callbacks, and safe to invoke
//     (their async half errors offline into the status property). The two
//     file-mode callbacks are NOT invoked here — their handlers open a native
//     file picker dialog, which must never pop during a test run — L2 pins
//     their wiring statically instead.
//
//  L2 (STATIC): each of the four handlers reaches its ChatterClient façade
//     method, and the settings screen fires all four callbacks.
// ============================================================================
#[test]
fn settings_message_backup_wires_reach_core() {
    let (rt, _tmp, _client, w) = wired_offline();
    let _guard = rt.enter(); // handlers tokio::spawn their async half

    // L1: status alias liveness through MainWindow.
    w.global::<chatter_ui::SettingsPane>()
        .set_settings_message_backup_status("status-probe".into());
    assert_eq!(
        w.global::<chatter_ui::SettingsPane>()
            .get_settings_message_backup_status()
            .as_str(),
        "status-probe",
        "settings-message-backup-status does not round-trip on the window"
    );

    // L1: server-mode wires run their real handlers without panicking.
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_server_message_backup("Va1idPin!x9".into());
    w.global::<chatter_ui::SettingsPane>()
        .invoke_settings_restore_message_backup("Va1idPin!x9".into());

    // L2 static (Rust): every handler reaches the core façade.
    let src = concat!(
        include_str!("../src/bin_ui/features/modals/settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/settings/account.rs"),
        include_str!("../src/bin_ui/features/modals/settings/ai.rs"),
        include_str!("../src/bin_ui/features/modals/settings/appearance.rs"),
        include_str!("../src/bin_ui/features/modals/settings/message_backup.rs"),
        include_str!("../src/bin_ui/features/modals/settings/notifications.rs"),
        include_str!("../src/bin_ui/features/modals/settings/privacy.rs"),
        include_str!("../src/bin_ui/features/modals/settings/recovery.rs"),
    );
    for (handler, core_call) in [
        (
            "on_settings_export_message_backup",
            ".export_message_backup(",
        ),
        (
            "on_settings_import_message_backup",
            ".import_message_backup(",
        ),
        (
            "on_settings_server_message_backup",
            ".enable_server_message_backup(",
        ),
        (
            "on_settings_restore_message_backup",
            ".restore_server_message_backup(",
        ),
    ] {
        let i = src
            .find(handler)
            .unwrap_or_else(|| panic!("{handler} not registered in settings.rs"));
        assert!(
            src[i..].contains(core_call),
            "{handler} must reach ChatterClient::{core_call} (dead/stub wire)"
        );
    }

    // L2 static (Slint): the settings screen fires all four callbacks.
    let screen = include_str!("../../../ui/settings/settings_screen.slint");
    for cb in [
        "root.export-message-backup(",
        "root.import-message-backup(",
        "root.server-message-backup(",
        "root.restore-message-backup(",
    ] {
        assert!(screen.contains(cb), "settings screen must fire {cb}");
    }
}

// WELCOME PAGE — first-run buttons land in main view (V49)
// ============================================================================

#[test]
fn welcome_page_buttons_are_wired() {
    let (_rt, _tmp, _client, w) = wired_offline();
    let client = _client.clone();
    chatter_ui::bin_ui::features::navigation::wire(&w, &client);

    // Registration parks the user on the welcome view; every button must exit it.
    w.set_current_view("welcome".into());
    w.global::<chatter_ui::AuthFlow>()
        .invoke_welcome_get_started();
    assert_eq!(
        w.get_current_view().as_str(),
        "main",
        "get-started did not reach main view"
    );

    w.set_current_view("welcome".into());
    w.global::<chatter_ui::AuthFlow>()
        .invoke_welcome_add_friends();
    assert_eq!(
        w.get_current_view().as_str(),
        "main",
        "add-friends did not reach main view"
    );
    assert_eq!(
        w.global::<chatter_ui::SidebarPane>()
            .get_active_tab()
            .as_str(),
        "contacts",
        "add-friends did not open the Contacts tab"
    );
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_friends_modal_tab()
            .as_str(),
        "find",
        "add-friends did not land on find tab"
    );

    w.global::<chatter_ui::SidebarPane>()
        .set_active_tab("chats".into());
    w.set_current_view("welcome".into());
    w.global::<chatter_ui::AuthFlow>()
        .invoke_welcome_browse_channels();
    assert_eq!(
        w.get_current_view().as_str(),
        "main",
        "browse-channels did not reach main view"
    );
    assert_eq!(
        w.get_active_modal().as_str(),
        "create-channel",
        "browse-channels did not open create-channel modal"
    );

    // Registration must route THROUGH welcome, not skip it (static wire proof —
    // the async register flow needs a live server, so assert on source).
    let src = include_str!("../src/bin_ui/features/auth/register.rs");
    assert!(
        src.contains(r#"set_current_view("welcome""#),
        "register success no longer routes through the welcome view"
    );
}

// ============================================================================
// FRIENDS MODAL — tab clicks reach the Rust refresh hook (V50)
// ============================================================================

#[test]
fn friends_modal_tab_switch_is_wired() {
    let (_rt, _tmp, client, w) = wired_offline();
    chatter_ui::bin_ui::features::modals::wire_friends_modal(&w, &client);

    // The historical bug: FriendsModal set its local active-tab but never fired
    // switch-tab, so no Rust hook could ever run. Prove the .slint now fires it.
    let slint_src = include_str!("../../../ui/modals/friends.slint");
    // Contacts normalizes "find" to "friends" while the Add sheet is open.
    let shield_change = slint_src
        .split_once("changed effective-private-mode => {")
        .unwrap()
        .1;
    assert!(shield_change.trim_start().starts_with(
        r#"if (root.showing-add || root.active-tab == "find") { root.switch-tab("find"); }"#
    ));
    // Click, keyboard and screen-reader activation share `open-tab`.
    let open_tab = &slint_src[slint_src
        .find("function open-tab(id: string) {")
        .expect("open-tab")..];
    assert!(
        slint_src.contains("clicked => { root.open-tab(tab.id); }")
            && open_tab[..open_tab.find("\n    }\n").unwrap()].contains("root.switch-tab(id);"),
        "FriendsModal tab click no longer fires switch-tab — Rust refresh hook is unreachable"
    );

    // And the production handler is registered + survives all tab values
    // (offline: refreshes no-op against empty stores, must not panic). The
    // handlers tokio::spawn their refreshes, so a reactor must be entered.
    let _guard = _rt.enter();
    for tab in ["find", "friends", "requests", "blocked"] {
        w.global::<chatter_ui::ModalHostState>()
            .invoke_friends_modal_switch_tab(tab.into());
    }
}

// ============================================================================
// PRESENCE PICKER — the status row in the self-view profile modal
// (ui/modals/user_profile.slint STATUS section) fires `change-user-status`,
// which must reach the production handler chain
// (features/status.rs → presence_integration::set_user_status): the manual
// mode persists to core settings (survives restart) and pins the wire status.
// Offline: settings write + in-process presence state need no server.
// ============================================================================

#[test]
fn presence_status_picker_reaches_core() {
    let (rt, _tmp, client, w) = wired_offline();
    chatter_ui::init_rt_handle(rt.handle().clone());
    chatter_ui::bin_ui::features::status::wire(&w, &client);
    // Presence writes are admitted only for the current signed-in session
    // (presence_facade.rs with_presence_publication); the picker exists only
    // then. In-memory fixture identity, no login or connection.
    client.testing_set_logged_in(
        chatter_core::domain::ids::UserId::new(),
        1,
        "Presence fixture".into(),
    );

    // Negative control: nothing persisted before the callback fires.
    assert_eq!(
        client.presence_mode().unwrap(),
        None,
        "precondition: no presence mode persisted"
    );

    // The picker's Away pill fires change-user-status("away").
    w.global::<chatter_ui::SidebarPane>()
        .invoke_change_user_status("away".into());
    // Handler persists synchronously-adjacent on a spawned task; give it a beat.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let got = client.presence_mode().unwrap();
        if got.as_deref() == Some("away") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "picker did NOT reach core: presence mode never persisted (dead wire), got {got:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Auto clears the manual override and persists as "auto".
    w.global::<chatter_ui::SidebarPane>()
        .invoke_change_user_status("auto".into());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if client.presence_mode().unwrap().as_deref() == Some("auto") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "auto mode did not persist"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Static half: the picker row actually invokes the callback chain.
    // The pills are their own component (ProfileStatusPicker) since the
    // profile split; the modal forwards its callback.
    let modal = include_str!("../../../ui/modals/user_profile.slint");
    let picker = include_str!("../../../ui/modals/profile_status_picker.slint");
    assert!(
        picker.contains("clicked => { root.change-status(opt.mode); root.expanded = false; }")
            && modal.contains("change-status(mode) => { root.change-status(mode); }"),
        "STATUS pills must fire change-status"
    );
    let app = include_str!("../../../ui/app_modal_host.slint");
    assert!(
        app.contains("SidebarPane.change-user-status(mode)"),
        "app must forward modal change-status into change-user-status"
    );
}

// FORWARD MESSAGE — confirm handler reaches core (V51)
// ============================================================================

#[test]
fn forward_message_confirm_is_wired_to_core() {
    let (_rt, _tmp, client, w) = wired_offline();
    let _guard = _rt.enter();
    chatter_ui::bin_ui::features::modals::wire_forward_message(&w, &client);

    // The old handler closed the modal and logged "not yet implemented" —
    // regression-proof its absence.
    let src = include_str!("../src/bin_ui/features/modals/forward.rs");
    assert!(
        !src.contains("not yet implemented"),
        "forward-message confirm handler is still a no-op stub"
    );
    assert!(
        src.contains("forward_to"),
        "forward-message confirm no longer calls ConversationHandle::forward_to"
    );

    // Dynamic: populate a target + source identity, fire confirm. Offline the
    // send fails (no session), but the handler must parse, dispatch, and leave
    // the modal OPEN on failure (only success closes it).
    use slint::{ModelRc, VecModel};
    let peer = "3f2c8a90-1111-2222-3333-444455556666";
    let targets = vec![chatter_ui::ForwardTarget {
        avatar_source: slint::Image::default(),
        is_anonymous: false,
        id: peer.into(),
        name: "Test Peer".into(),
        target_type: "dm".into(),
        private_channel: false,
    }];
    w.global::<chatter_ui::ModalHostState>()
        .set_forward_targets(ModelRc::new(VecModel::from(targets)));
    w.global::<chatter_ui::ModalHostState>()
        .set_forward_sources(ModelRc::new(VecModel::from(vec![
            slint::SharedString::from(format!("{peer}:123456789")),
        ])));
    chatter_ui::bin_ui::features::back::push(&w, "forward-message");
    w.global::<chatter_ui::ModalHostState>()
        .invoke_forward_message(peer.into());
    assert_eq!(
        w.get_active_modal().as_str(),
        "forward-message",
        "modal must stay open until the async send reports success"
    );
}

// ============================================================================
// SESSIONS — revoke paths must rotate sender keys (V52)
// ============================================================================

#[test]
fn session_revoke_routes_through_sender_key_rotation() {
    // The UI's revoke buttons call client.revoke_session / revoke_all_other_sessions.
    // Historical bug: those routed to a server-only revoke that skipped sender-key
    // rotation, while the rotating path (revoke_and_rotate) was unreachable.
    let core_src = include_str!("../../chatter-core/src/client/account_settings.rs");
    let revoke_fn = core_src
        .split("pub async fn revoke_session")
        .nth(1)
        .expect("revoke_session facade exists");
    assert!(
        revoke_fn[..revoke_fn.find("pub async fn").unwrap_or(revoke_fn.len())]
            .contains("revoke_and_rotate"),
        "revoke_session no longer routes through revoke_and_rotate — revoked \
         devices would keep working sender keys"
    );
}

// ============================================================================
// CONNECTION BANNER DISMISSAL — the banner can be closed, the outage cannot.
//
// Dismissing is presentational only. Both sidebar layouts must still show
// and announce the outage independently of the banner.
// ============================================================================
#[test]
fn phone_shows_one_outage_then_brief_recovery_across_retries() {
    require_element_queries();
    let w = boot();
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    w.set_current_view("main".into());
    w.global::<chatter_ui::AuthFlow>().set_is_signed_in(true);
    let button = |label: &str| {
        testing::ElementHandle::find_by_accessible_label(&w, label)
            .any(|e| e.accessible_enabled() == Some(true) && e.size().width > 0.0)
    };
    let status = |state: &str, offline| {
        w.set_connection_status(state.into());
        w.set_server_unreachable(offline);
        settle_view_handoff();
    };
    let advance = |ms| {
        testing::mock_elapsed_time(std::time::Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    };
    let dismiss = "Dismiss the connection banner";
    let red = "Activity · Server unreachable";
    let green = "Activity · Connection restored";
    status("connecting", false);
    assert!(!button(dismiss));
    status("connected", false);
    assert!(!button(dismiss) && !button(green));
    status("disconnected", true);
    assert!(button(dismiss) && button(red));
    advance(2200);
    assert!(!button(dismiss) && button(red));

    status("connecting", false);
    status("reconnecting", true);
    status("failed", true);
    assert!(!button(dismiss) && button(red));
    status("connected", false);
    assert!(button(dismiss) && button(green) && !button(red));
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Connection restored")
            .any(|e| e.size().width > 0.0)
    );
    // status() has advanced ~1s. Expire the 2s toast, then let it slide
    // off the bell before checking the green dot on its own.
    advance(1100);
    advance(400);
    assert!(!button(dismiss) && button(green));
    advance(1100);
    assert!(!button(dismiss) && !button(green) && button("Activity"));

    // A fresh outage during recovery must get its own full 3s notice.
    status("failed", true);
    status("connected", false);
    status("failed", true);
    advance(1600);
    assert!(button(dismiss) && button(red) && !button(green));
    advance(500);
    assert!(!button(dismiss) && button(red));
}

#[test]
fn sidebar_announces_a_dismissed_outage_until_reconnect() {
    require_element_queries();
    let w = boot();
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));
    w.set_current_view("main".into());
    let button = |label: &str| {
        testing::ElementHandle::find_by_accessible_label(&w, label)
            .find(|e| e.accessible_enabled() == Some(true) && e.size().width > 0.0)
    };
    let dismiss = "Dismiss the connection banner";
    w.set_connection_status("failed".into());
    w.set_server_unreachable(true);
    settle_view_handoff();
    button(dismiss)
        .expect("outage banner")
        .invoke_accessible_default_action();
    settle_view_handoff();
    assert!(button(dismiss).is_none());
    assert!(button("Activity · Server unreachable").is_some());

    w.global::<chatter_ui::SidebarPane>()
        .set_sidebar_collapsed(true);
    settle_view_handoff();
    let warning = "Expand sidebar · Server unreachable";
    assert!(button(warning).is_some());
    w.set_connection_status("connected".into());
    w.set_server_unreachable(false);
    settle_view_handoff();
    assert!(button(warning).is_none());
    assert!(button("Expand sidebar · Connection restored").is_some());
    button(dismiss)
        .expect("recovery banner")
        .invoke_accessible_default_action();
    settle_view_handoff();
    assert!(button(dismiss).is_none());
    assert!(button("Expand sidebar · Connection restored").is_some());
    testing::mock_elapsed_time(std::time::Duration::from_secs(4));
    settle_view_handoff();
    assert!(button("Expand sidebar").is_some());

    w.set_connection_status("failed".into());
    w.set_server_unreachable(true);
    settle_view_handoff();
    assert!(
        button(dismiss).is_some(),
        "next outage must show a new banner"
    );
}

// ============================================================================
// ANDROID BACK KEY — the press must reach Rust, and must pop in-app layers
// before it is ever allowed to leave the app.
//
// The shipped defect: Back was a no-op. Nothing at the UI layer consumed it, so
// an open modal could not be closed with it, and (worse) a user in Settings —
// whose only other exit renders as a tofu box — was stranded.
// ============================================================================

/// LAYER 1: the decision itself. Back with a modal up closes the modal.
#[test]
fn back_press_closes_the_open_modal() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    chatter_ui::bin_ui::features::back::push(&w, "sessions");
    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "back with a modal open must report the press as consumed in-app"
    );
    assert_eq!(
        w.get_active_modal().as_str(),
        "none",
        "back did NOT close the open modal"
    );

    // Through the Slint callback too (that is what the FocusScope invokes).
    chatter_ui::bin_ui::features::back::push(&w, "create-channel");
    w.invoke_back_pressed();
    assert_eq!(
        w.get_active_modal().as_str(),
        "none",
        "the back-pressed callback is not wired to the modal-closing handler"
    );

    // With nothing open the press falls through to backgrounding the task
    // (a no-op off Android) and must not disturb modal state.
    assert!(
        !chatter_ui::bin_ui::features::back::handle_back(&w),
        "back with no modal open must fall through to backgrounding"
    );
    assert_eq!(w.get_active_modal().as_str(), "none");
}

/// Back with the message context menu open closes the menu and stays in the
/// conversation. It used to pop the conversation and leave the menu floating
/// over the conversation list.
#[test]
fn back_press_closes_the_message_context_menu_first() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::ChatPane>()
        .set_context_menu_visible(true);
    assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_context_menu_visible(),
        "back did not close the context menu"
    );
    assert!(
        w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "back left the conversation instead of closing the menu"
    );
}

/// Back inside a mobile conversation returns to the conversation list rather
/// than leaving the app. On a phone the list and the chat are separate screens,
/// and Back out of a chat backgrounding the whole app is the defect this pins.
#[test]
fn back_press_pops_the_mobile_conversation_pane() {
    use slint::ComponentHandle;
    let w = boot();
    // Compact (phone) layout: touch platform AND a window under 600 dp. On a
    // two-pane tablet Back has no chat pane to pop.
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    chatter_ui::bin_ui::features::back::wire(&w);

    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "back inside a conversation must be consumed in-app, not fall through"
    );
    assert!(
        !w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "back did NOT return to the conversation list"
    );

    // Back at the list falls through to backgrounding, as before.
    assert!(
        !chatter_ui::bin_ui::features::back::handle_back(&w),
        "back at the conversation list must fall through to backgrounding"
    );

    // A modal over a conversation pops the MODAL first — the conversation is
    // the layer underneath and must survive that press.
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    chatter_ui::bin_ui::features::back::push(&w, "forward-message");
    assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
    assert_eq!(w.get_active_modal().as_str(), "none");
    assert!(
        w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "closing a modal must not also pop the conversation underneath it"
    );
}

/// The composer emoji picker stays open across insertions, so Back has to be
/// able to dismiss it — otherwise Back with the picker up backgrounds the app
/// (§112u).
#[test]
fn back_press_closes_the_composer_emoji_picker() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    w.global::<chatter_ui::ChatPane>()
        .set_composer_emoji_picker_visible(true);
    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "back with the emoji picker open must be consumed in-app"
    );
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_composer_emoji_picker_visible(),
        "back did NOT close the emoji picker"
    );

    w.global::<chatter_ui::ChatPane>()
        .set_composer_gif_picker_visible(true);
    assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_composer_gif_picker_visible(),
        "back did NOT close the GIF picker"
    );
}

/// The unified search palette is an overlay, not a stacked screen, so
/// Back fell through it and backgrounded the app with the palette still up
/// (§112u).
#[test]
fn back_press_closes_the_unified_search_palette() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    w.global::<chatter_ui::SearchPane>()
        .set_unified_search_open(true);
    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "back with the search palette open must be consumed in-app"
    );
    assert!(
        !w.global::<chatter_ui::SearchPane>()
            .get_unified_search_open(),
        "back did NOT close the palette"
    );
}

/// Back while a call rang popped the chat UNDER the full-screen ring (FX3).
/// The ring is drawn over everything, so Back is its: it hides the ring
/// (Signal) and the call keeps ringing — `incoming-call-visible` is what the
/// call code reads, so it must stay set — with nothing underneath popped.
#[test]
fn back_while_ringing_hides_the_ring_and_pops_nothing_under_it() {
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    assert!(w.get_compact_layout(), "precondition: a phone-width window");
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::CallView>()
        .set_incoming_call_visible(true);

    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "Back while ringing must be consumed"
    );
    assert!(
        w.global::<chatter_ui::CallView>()
            .get_incoming_call_minimized(),
        "Back must hide the ring"
    );
    assert!(
        w.global::<chatter_ui::CallView>()
            .get_incoming_call_visible(),
        "the call must keep ringing"
    );
    assert!(
        w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "Back while ringing popped the chat underneath"
    );

    // With the ring hidden, the next Back is the chat's again.
    assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
    assert!(!w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat());
}

/// The palette's query field takes focus on open; picking a result closes the
/// palette and destroys that field, leaving NOTHING focused — so the next Back
/// key reached no FocusScope and did nothing (RC20: search → open chat → Back
/// dead, 3/3). The real key event must still reach `back-pressed`.
#[test]
fn back_key_still_arrives_after_the_search_palette_closes() {
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    let scale = w.window().scale_factor();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1000.0, 800.0)
                .to_physical(scale)
                .to_logical(scale),
        });

    w.global::<chatter_ui::SearchPane>()
        .set_unified_search_open(true);
    // A redraw instantiates the palette, whose field focuses itself on init.
    w.window().request_redraw();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1000.0, 801.0)
                .to_physical(scale)
                .to_logical(scale),
        });
    slint::platform::update_timers_and_animations();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "r".into() });
    assert_eq!(
        w.global::<chatter_ui::SearchPane>()
            .get_unified_search_query()
            .as_str(),
        "r",
        "precondition: the palette's field must hold focus, or this test proves nothing"
    );
    // A result was picked: the palette closes itself (app.slint's
    // `conversation-selected` handler).
    w.global::<chatter_ui::SearchPane>()
        .set_unified_search_open(false);
    slint::platform::update_timers_and_animations();

    // Any Back-consuming layer will do as the witness; selection mode needs
    // no core.
    w.global::<chatter_ui::ChatPane>().set_selection_mode(true);
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Back.into(),
        });
    assert!(
        !w.global::<chatter_ui::ChatPane>().get_selection_mode(),
        "Back after closing the search palette never reached back-pressed — the \
         palette's field took focus with it"
    );
}

/// On a phone the composer drops its focus when the emoji/GIF picker opens, so
/// the panel replaces the keyboard. That left NOTHING focused, and the Back
/// meant to close the picker went nowhere (S9 + S25). Opening a picker on a
/// phone must hand focus to back-scope instead. The palette's field stands in
/// for the composer as the focused text field.
#[test]
fn opening_a_composer_picker_on_a_phone_keeps_back_alive() {
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    w.set_is_mobile_platform(true);
    let scale = w.window().scale_factor();
    let resize = |h: f32| {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::Resized {
                size: slint::LogicalSize::new(1000.0, h)
                    .to_physical(scale)
                    .to_logical(scale),
            });
    };
    resize(800.0);

    w.global::<chatter_ui::SearchPane>()
        .set_unified_search_open(true);
    w.window().request_redraw();
    resize(801.0);
    slint::platform::update_timers_and_animations();
    // On a phone the palette is one of the menus that drop text focus to
    // back-scope (`other-menu-open`, 2817c408); its field takes focus back
    // from its own 50ms timer (unified_search.slint), so let that fire.
    testing::mock_elapsed_time(std::time::Duration::from_millis(100));
    slint::platform::update_timers_and_animations();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "r".into() });
    assert_eq!(
        w.global::<chatter_ui::SearchPane>()
            .get_unified_search_query()
            .as_str(),
        "r",
        "precondition: a text field must hold focus, or this test proves nothing"
    );

    for gif in [false, true] {
        if gif {
            w.global::<chatter_ui::ChatPane>()
                .set_composer_gif_picker_visible(true);
        } else {
            w.global::<chatter_ui::ChatPane>()
                .set_composer_emoji_picker_visible(true);
        }
        slint::platform::update_timers_and_animations();
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "x".into() });
        assert_eq!(
            w.global::<chatter_ui::SearchPane>()
                .get_unified_search_query()
                .as_str(),
            "r",
            "the text field kept focus while a picker opened on a phone (gif={gif})"
        );
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Back.into(),
            });
        assert!(
            !w.global::<chatter_ui::ChatPane>()
                .get_composer_emoji_picker_visible()
                && !w
                    .global::<chatter_ui::ChatPane>()
                    .get_composer_gif_picker_visible(),
            "a real Back did not close the picker (gif={gif})"
        );
    }
}

/// New Channel on a phone: the keyboard could not be put away, covering
/// "Who can join?". The IME's Done (delivered as Return) on the name moves to
/// Description, Done there drops focus, and `release-text-focus` (what
/// Android's Back calls after hiding the keyboard) drops it too — each without
/// stranding the Back key.
#[test]
fn new_channel_done_and_back_put_the_keyboard_away() {
    use slint::ComponentHandle;
    require_element_queries();
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    w.set_is_mobile_platform(true);
    let scale = w.window().scale_factor();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(400.0, 800.0)
                .to_physical(scale)
                .to_logical(scale),
        });
    chatter_ui::bin_ui::features::back::push(&w, "create-channel");
    // The modal mounts from `changed active-modal` (app.slint →
    // AppModalTransitions.present-active-modal), which runs on the next tick.
    slint::platform::update_timers_and_animations();
    w.window().request_redraw();
    // Let the card's entrance animation settle so clicks land on the fields.
    testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
    // Since 3cf2b504 a phone sheet mounts offscreen and starts its slide from
    // a one-frame timer; fire it, then let the slide finish.
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
    }
    slint::platform::update_timers_and_animations();

    let key = |t: slint::SharedString| {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: t.clone() });
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: t });
    };
    let ret: slint::SharedString = slint::platform::Key::Return.into();

    let name = testing::ElementHandle::find_by_accessible_label(&w, "Channel name")
        .next()
        .expect("the New Channel name field is not on screen");
    name.mock_single_click(slint::platform::PointerEventButton::Left);
    key("a".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_name()
            .as_str(),
        "a",
        "precondition: the name field must take typing"
    );

    key(ret.clone());
    key("d".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_name()
            .as_str(),
        "a",
        "Done on the name did not leave the name field"
    );
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_description()
            .as_str(),
        "d",
        "Done on the name did not move focus to Description"
    );

    key(ret.clone());
    key("z".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_description()
            .as_str(),
        "d",
        "Done on Description did not drop focus — the keyboard stays up"
    );

    // The first lookup found the placeholder Text, which typing removed: look
    // the field itself up. And a second tap on the same spot right after the
    // first is a double tap (word select, so "b" would replace "a"); a user's
    // second tap comes seconds later.
    let name = testing::ElementHandle::find_by_accessible_label(&w, "Channel name")
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::TextInput))
        .expect("the New Channel name field is not on screen");
    testing::mock_elapsed_time(std::time::Duration::from_millis(2000));
    slint::platform::update_timers_and_animations();
    name.mock_single_click(slint::platform::PointerEventButton::Left);
    key("b".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_name()
            .as_str(),
        "ab"
    );
    w.invoke_release_text_focus();
    key("c".into());
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_create_channel_name()
            .as_str(),
        "ab",
        "release-text-focus left the name field focused (Back hid the keyboard only on screen)"
    );

    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Back.into(),
        });
    assert_eq!(
        w.get_active_modal().as_str(),
        "none",
        "Back stopped arriving after focus was released"
    );
}

/// Back inside a thread returns to the conversation, not to the chat list.
/// The thread panel covers the chat pane on a phone, so skipping this layer
/// jumped two levels up (§112s).
#[test]
fn back_press_pops_the_thread_panel_before_the_conversation() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    let closed = std::rc::Rc::new(std::cell::Cell::new(false));
    let flag = closed.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_close_thread_clicked(move || flag.set(true));

    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::ChatPane>()
        .set_thread_panel_visible(true);

    assert!(
        chatter_ui::bin_ui::features::back::handle_back(&w),
        "back inside a thread must be consumed in-app"
    );
    assert!(closed.get(), "back did NOT close the thread panel");
    assert!(
        w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "closing a thread must not also pop the conversation underneath it"
    );
}

/// LAYER 2: the KEY EVENT actually reaches that decision.
///
/// This is the half the bug report was about — the backend already maps
/// `Keycode::Back` to `Key::Back` (vendor/i-slint-backend-android-activity/
/// androidwindowadapter.rs), but `WindowInner::process_key_input` only delivers
/// a key to the focus item and its ANCESTORS. With no focus item and no
/// top-level FocusScope, Back went nowhere. Dispatching the real event proves
/// `forward-focus: back-scope` + the wrapping FocusScope closed that gap.
#[test]
fn back_key_event_reaches_the_handler() {
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    chatter_ui::bin_ui::features::back::push(&w, "sessions");

    // Give the window a real geometry first. `process_key_input` drops the
    // focus item when `ItemRc::is_visible()` is false, and an unshown headless
    // window has a zero-size root — the key would be discarded before it ever
    // reached back-scope, for a reason that has nothing to do with the wire.
    let scale = w.window().scale_factor();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1000.0, 800.0)
                .to_physical(scale)
                .to_logical(scale),
        });

    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Back.into(),
        });

    assert_eq!(
        w.get_active_modal().as_str(),
        "none",
        "a real Key::Back window event never reached back-pressed — the top-level \
         FocusScope is not receiving key events (check `forward-focus: back-scope`)"
    );
}

/// App lock (78fd3d41): the lock screen's PIN field takes focus, so a real
/// Back key is delivered to that field and must bubble to back-pressed. While
/// locked, Back leaves the app (Signal's lock screen does the same) and pops
/// NOTHING: the layers hidden behind the lock screen stay as they were. After
/// unlocking, Back works on the app again.
#[test]
fn back_on_the_lock_screen_leaves_the_app_and_pops_nothing() {
    use slint::ComponentHandle;
    use std::{cell::Cell, rc::Rc};
    require_element_queries();
    let w = boot();
    chatter_ui::bin_ui::features::back::push(&w, "sessions");
    let scale = w.window().scale_factor();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1000.0, 800.0)
                .to_physical(scale)
                .to_logical(scale),
        });
    let presses = Rc::new(Cell::new(0u32));
    let consumed = Rc::new(Cell::new(None));
    {
        let (weak, presses, consumed) = (w.as_weak(), presses.clone(), consumed.clone());
        w.on_back_pressed(move || {
            presses.set(presses.get() + 1);
            consumed.set(Some(chatter_ui::bin_ui::features::back::handle_back(
                &weak.upgrade().unwrap(),
            )));
        });
    }

    w.global::<chatter_ui::AppLockPane>().set_locked(true);
    slint::platform::update_timers_and_animations();
    assert_eq!(
        testing::ElementHandle::find_by_accessible_label(&w, "PIN")
            .filter(|e| e.accessible_role() == Some(testing::AccessibleRole::TextInput))
            .count(),
        1,
        "the lock screen's PIN field was not instantiated"
    );
    // The PIN field holds focus: typed text lands in it.
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "7".into() });
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyReleased { text: "7".into() });
    assert_eq!(
        w.global::<chatter_ui::AppLockPane>().get_pin().as_str(),
        "7",
        "the PIN field does not hold focus on the lock screen"
    );

    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Back.into(),
        });
    assert_eq!(
        presses.get(),
        1,
        "Back from the focused PIN field never reached back-pressed"
    );
    assert_eq!(
        consumed.get(),
        Some(false),
        "Back on the lock screen must fall through to leaving the app"
    );
    assert_eq!(
        w.get_active_modal().as_str(),
        "sessions",
        "Back on the lock screen popped a layer hidden behind it"
    );

    w.global::<chatter_ui::AppLockPane>().set_locked(false);
    slint::platform::update_timers_and_animations();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Back.into(),
        });
    assert_eq!(
        presses.get(),
        2,
        "after unlocking, Back no longer reaches back-pressed (focus was lost with the PIN field)"
    );
    assert_eq!(consumed.get(), Some(true));
    assert_eq!(w.get_active_modal().as_str(), "none");
}

/// The Back scope must not become a focus thief. It is an ancestor of the whole
/// app including the message composer, so if it grabbed focus on click or on Tab
/// the composer would lose the caret mid-typing. Both are switched off, and Back
/// still works because unhandled keys bubble UP the focus chain rather than
/// requiring the scope to hold focus itself.
#[test]
fn back_scope_does_not_steal_focus_from_text_input() {
    let app = include_str!("../../../ui/app.slint");
    let at = app
        .find("back-scope := FocusScope")
        .expect("the top-level back FocusScope is gone; Back cannot be observed");
    assert!(
        app.contains("forward-focus: back-scope;"),
        "without forward-focus nothing holds focus at startup and Back is dropped"
    );
    // back-scope must be an ANCESTOR of every focusable item: nothing may sit
    // beside it at the window's top level, or Back is lost while that thing's
    // TextInput holds focus.
    let after = &app[at..];
    // The wash and desktop window rim are decorative overlays.
    assert!(
        after
            .lines()
            .skip(1)
            .filter(|l| l.starts_with("    ") && !l.starts_with("     "))
            .all(|l| matches!(
                l.trim(),
                "}" | "ShieldWash {" | "if DesktopChrome.frame-inset > 0px: Rectangle {"
            ) || l.trim().is_empty()
                || l.trim_start().starts_with("//")),
        "an element was added beside back-scope instead of inside it"
    );
    let wash = include_str!("../../../ui/anon_mode/shield_wash.slint");
    for focusable in [
        "TextInput",
        "FocusScope",
        "TouchArea",
        "Input {",
        "Flickable",
    ] {
        assert!(
            !wash.contains(focusable),
            "ShieldWash sits beside back-scope, so it must stay non-interactive ({focusable})"
        );
    }
    let rim = "if DesktopChrome.frame-inset > 0px: Rectangle {";
    let start = after.find(rim).expect("desktop window rim");
    let rim_body = block_around(after, start + rim.len(), 1);
    assert!(
        !rim_body[1..rim_body.len() - 1].contains('{'),
        "the window rim beside back-scope must stay a leaf Rectangle"
    );
    // Shortcuts live in AppShortcuts (ui/app_shortcuts.slint) since the app split.
    let main = &after[..after
        .find("shortcuts := AppShortcuts {")
        .expect("shortcut scope moved")];
    assert!(
        main.contains("focus-on-click: false;"),
        "back-scope would steal focus from the composer on every stray tap"
    );
    assert!(
        main.contains("focus-on-tab-navigation: false;"),
        "back-scope would swallow a Tab stop over the whole window"
    );
    // Back and drawer Escape are consumed; ordinary typing keeps bubbling.
    assert!(
        main.contains("if (event.text == Key.Back || (event.text == Key.Escape")
            && main.contains(
                "ChatPane.composer-emoji-picker-visible || ChatPane.composer-gif-picker-visible"
            )
            && main.contains("return reject;"),
        "back-scope must reject ordinary keys and limit Escape to the drawer, or it \
         would eat text input"
    );
    // The key-UP must be swallowed too. Android's default Back fires off
    // ACTION_UP, so consuming only the press would let one physical press both
    // close a modal AND finish the Activity.
    assert!(
        main.contains("key-released(event) => {")
            && main.contains("return event.text == Key.Back || (event.text == Key.Escape"),
        "back-scope does not consume the Back key-up; Android's default Back \
         handler can still fire behind us"
    );
}

/// Typing is unaffected: a plain character dispatched at the window is not
/// consumed by back-scope and does not fire the back handler.
#[test]
fn back_scope_ignores_ordinary_typing() {
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);
    chatter_ui::bin_ui::features::back::push(&w, "sessions");

    let scale = w.window().scale_factor();
    w.window()
        .dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(1000.0, 800.0)
                .to_physical(scale)
                .to_logical(scale),
        });

    for text in ["a", "Z", " "] {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: text.into() });
    }

    assert_eq!(
        w.get_active_modal().as_str(),
        "sessions",
        "an ordinary key press was treated as Back — back-scope is over-matching"
    );
}

/// ORDERING: selection mode is the innermost layer and must pop FIRST.
///
/// The regression this guards: one Back press while multi-selecting inside an
/// open modal jumping straight past the selection to close the modal (or worse,
/// to background the app), losing the user's selection AND their place.
#[test]
fn back_pops_selection_mode_before_the_modal() {
    let w = boot();
    chatter_ui::bin_ui::features::back::wire(&w);

    w.global::<chatter_ui::ChatPane>().set_selection_mode(true);
    chatter_ui::bin_ui::features::back::push(&w, "sessions");

    w.invoke_back_pressed();

    assert!(
        !w.global::<chatter_ui::ChatPane>().get_selection_mode(),
        "back did not exit message multi-select — it is the innermost layer and \
         must pop first"
    );
    assert_eq!(
        w.get_active_modal().as_str(),
        "sessions",
        "back popped TWO layers at once: selection mode AND the modal. One press, \
         one layer"
    );

    // Second press now takes the modal.
    w.invoke_back_pressed();
    assert_eq!(
        w.get_active_modal().as_str(),
        "none",
        "the second back press did not close the modal"
    );
}

/// UX1 (R4 P0-1): the current tab and the screens pushed over it are separate
/// state. With one `active-modal` slot for both, Back always landed on Chats,
/// Sessions/Link device replaced Settings instead of stacking on it, and
/// someone else's profile lit the Profile tab.
#[test]
fn back_pops_the_modal_stack_before_leaving_the_tab() {
    use chatter_ui::bin_ui::features::back;
    let w = boot();
    back::wire(&w);
    let tab = |w: &MainWindow| {
        w.global::<chatter_ui::SidebarPane>()
            .get_active_tab()
            .to_string()
    };
    let top = |w: &MainWindow| w.get_active_modal().to_string();

    // Profile menu › Settings › Sessions › Link device, pushed through the
    // Slint callback. Settings is pushed, not a tab (UX3).
    w.global::<chatter_ui::SidebarPane>()
        .set_active_tab("profile".into());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_nav_push("settings".into());
    assert!(
        w.global::<chatter_ui::ModalHostState>().get_settings_open(),
        "pushing Settings did not raise settings-open"
    );
    w.global::<chatter_ui::ModalHostState>()
        .invoke_nav_push("sessions".into());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_nav_push("link-device-approve".into());
    assert_eq!(top(&w), "link-device-approve");
    assert!(back::handle_back(&w));
    assert_eq!(
        top(&w),
        "sessions",
        "Back from Link device must return to Sessions"
    );
    assert!(
        w.global::<chatter_ui::ModalHostState>().get_settings_open(),
        "Settings must stay mounted under Sessions"
    );
    assert!(back::handle_back(&w));
    assert_eq!(
        top(&w),
        "settings",
        "Back from Sessions must return to Settings, not Chats"
    );
    assert!(back::handle_back(&w));
    assert_eq!(
        (tab(&w), top(&w)),
        ("profile".into(), "none".into()),
        "Back from Settings must return to the account menu"
    );
    assert!(
        !w.global::<chatter_ui::ModalHostState>().get_settings_open(),
        "popping Settings left settings-open set"
    );
    assert!(
        back::handle_back(&w),
        "Back on a non-Chats tab must be consumed"
    );
    assert_eq!(tab(&w), "chats", "Back from a root tab must go to Chats");
    assert!(
        !back::handle_back(&w),
        "Back on Chats with nothing open backgrounds the app"
    );

    // A profile opened from Contacts is pushed over Contacts, never the Profile tab.
    w.global::<chatter_ui::SidebarPane>()
        .set_active_tab("contacts".into());
    back::push(&w, "user-profile");
    assert_eq!(tab(&w), "contacts", "opening a profile changed the tab");
    assert!(back::handle_back(&w));
    assert_eq!(
        (tab(&w), top(&w)),
        ("contacts".into(), "none".into()),
        "Back from a profile must land on Contacts"
    );

    // close() takes what the closed screen opened with it; closing a screen
    // that is not open (a late async completion) changes nothing.
    back::push(&w, "sessions");
    back::push(&w, "link-device-approve");
    back::close(&w, "forward-message");
    assert_eq!(top(&w), "link-device-approve");
    w.global::<chatter_ui::ModalHostState>()
        .invoke_nav_close("sessions".into());
    assert_eq!(top(&w), "none");

    // Re-pushing an open screen moves it to the top instead of stacking a copy.
    back::push(&w, "sessions");
    back::push(&w, "jarvis-memory");
    back::push(&w, "sessions");
    assert_eq!(
        slint::Model::row_count(&w.global::<chatter_ui::ModalHostState>().get_modal_stack()),
        2
    );
    w.global::<chatter_ui::ModalHostState>().invoke_nav_pop();
    assert_eq!(top(&w), "jarvis-memory");

    // Opening a conversation / logout: nothing stays over the Chats tab.
    back::reset_to_chats(&w);
    assert_eq!((tab(&w), top(&w)), ("chats".into(), "none".into()));
}

/// The bottom tab bar and the return-to-call bar are layered UNDER every
/// pushed modal (z -1, with the chat column at -2, the Chats FAB at -0.5
/// between the dock and the modals), so a dialog's backdrop
/// dims them and takes their taps; the tab screens sit at the same layer,
/// declared before the bar, so they never cover it. And the bar highlights
/// `active-tab`, not something derived from whichever modal is open.
#[test]
fn tab_bar_and_call_bar_sit_under_pushed_modals() {
    let app = include_str!("../../../ui/app.slint");
    let tabs = include_str!("../../../ui/app_tab_screens.slint");
    let settings = include_str!("../../../ui/app_settings_host.slint");
    let chrome = include_str!("../../../ui/app_bottom_chrome.slint");
    // The element's own property list: from its header to its first nested
    // block or its end, so a `z` of some child can never satisfy it.
    let props = |host: &str| {
        let at = app
            .find(host)
            .unwrap_or_else(|| panic!("app.slint lost `{host}`"))
            + host.len();
        let end = app[at..].find(['{', '}']).map_or(app.len(), |e| at + e);
        &app[at..end]
    };
    for host in ["AppTabScreens {", "AppSettingsHost {", "AppBottomChrome {"] {
        assert!(
            props(host).contains("z: -1;"),
            "`{host}` must sit below modals"
        );
    }
    for host in ["AppModalHost {", "AppSecondaryModals {"] {
        assert!(props(host).contains("z: 0;"), "`{host}` must cover tabs");
    }
    assert!(chrome.contains("if root.bottom-nav-visible: AppBottomNavigation {"));
    assert!(chrome.contains("selected-tab <=> SidebarPane.active-tab;"));
    assert!(
        chrome.contains(")): ReturnToCallBar {")
            && chrome.contains("if root.fab-visible: ComposeFab {")
    );
    for screen in [
        r#"if SidebarPane.active-tab == "calls": CallHistoryScreen {"#,
        r#"if SidebarPane.active-tab == "contacts": FriendsModal {"#,
        r#"if SidebarPane.active-tab == "profile": AccountMenu {"#,
    ] {
        let at = tabs
            .find(screen)
            .unwrap_or_else(|| panic!("tab screen lost `{screen}`"))
            + screen.len();
        // Only the element's own properties (depth 1), wherever they sit
        // among its handlers: a child's `z` must not satisfy it.
        let (mut depth, mut own) = (1usize, String::new());
        for c in tabs[at..].chars() {
            match c {
                '{' => depth += 1,
                '}' if depth == 1 => break,
                '}' => depth -= 1,
                _ if depth == 1 => own.push(c),
                _ => {}
            }
        }
        assert!(own.contains("z: -1;"), "`{screen}` must sit below modals");
    }
    assert!(settings.contains("if ModalHostState.settings-open: SettingsScreen {"));
}

// ============================================================================
// Message multi-select — the SELECTION wires reach the selection store.
//
// The hold gesture's tier 2 and the menu's "Select" item both land here, so
// this is the wire that has to hold: without it the bubbles mark themselves and
// nothing else in the app ever learns a selection exists.
//
//  L1 (DYNAMIC): toggling a message runs the real handler, sets selection mode,
//    publishes the count, and marks the row in the model.
//  L2 (STATIC, Slint): the bubble's hold timers fire selection-toggled, the
//    menu carries a Select item, and a tap in selection mode toggles rather
//    than opening the message.
// ============================================================================
#[test]
fn message_selection_toggle_reaches_the_selection_store() {
    use slint::Model;
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::chat::wire(&w, &client);

    // Two rows to select between, so "marks the right one" is a real assertion.
    let mut a = chatter_ui::MessageItemData::default();
    a.message_id = "msg-a".into();
    let mut b = chatter_ui::MessageItemData::default();
    b.message_id = "msg-b".into();
    w.global::<chatter_ui::ChatPane>()
        .set_messages(slint::ModelRc::new(slint::VecModel::from(vec![a, b])));

    // L1 dynamic: selecting one message turns the mode on and marks that row.
    w.global::<chatter_ui::ChatPane>()
        .invoke_message_selection_toggled("msg-a".into());
    assert!(
        w.global::<chatter_ui::ChatPane>().get_selection_mode(),
        "toggling a message must enter selection mode"
    );
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_selected_message_count(),
        1,
        "the count must reach the selection bar"
    );
    let rows = w.global::<chatter_ui::ChatPane>().get_messages();
    assert!(
        rows.row_data(0).unwrap().selected,
        "the selected row must be marked"
    );
    assert!(
        !rows.row_data(1).unwrap().selected,
        "an unselected row must NOT be marked"
    );

    // Deselecting the last one leaves the mode entirely — a selection bar
    // reading "0 selected" with a dead delete button is a dead end.
    w.global::<chatter_ui::ChatPane>()
        .invoke_message_selection_toggled("msg-a".into());
    assert!(
        !w.global::<chatter_ui::ChatPane>().get_selection_mode(),
        "deselecting the last message must exit selection mode"
    );
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_selected_message_count(),
        0
    );
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_messages()
            .row_data(0)
            .unwrap()
            .selected,
        "the mark must be cleared"
    );

    // L2 static (Slint): the hold gesture is what fires this on a touch screen.
    let item_src = include_str!("../../../ui/chat/message_item.slint");
    assert!(
        item_src.contains("tier1-timer"),
        "the press-and-hold timer must exist on the bubble — right-click is \
         unreachable from a finger (the Android backend only makes \
         PointerEventButton::Right from a real secondary mouse button)"
    );
    assert!(
        item_src.contains("root.selection-toggled(root.message-id)"),
        "tier 2 of the hold, and a tap while in selection mode, must fire \
         selection-toggled with the message id"
    );

    // L2 static (Slint): the discoverable route, for anyone who never finds the
    // longer hold.
    let menu_src = include_str!("../../../ui/chat/message_context_menu.slint");
    let marker = "if root.can-select: MenuItem {";
    let start = menu_src.find(marker).expect("Select menu item");
    let select = block_around(menu_src, start + marker.len(), 1);
    assert!(
        select.contains(r#"label: @tr("Select");"#)
            && squash(select).contains("clicked => { root.select-clicked(root.message-id);"),
        "the message menu must carry a Select item wired to select-clicked"
    );
}

/// The floating reply/react/thread/more bar over a message bubble is
/// POINTER-only.
///
/// `has-hover` is true while a finger is DOWN — Slint raises it from any
/// pointer event carrying a position — so on Android the bar blinked into
/// existence mid-press and vanished on release, including during a plain
/// scroll. It was never aimable, and press-and-hold already opens the same
/// actions as a real menu.
#[test]
fn the_message_hover_action_bar_never_appears_on_touch() {
    let item_src = include_str!("../../../ui/chat/message_item.slint");
    assert!(
        item_src.contains(
            "property <bool> is-hovered: !root.mobile && !root.menu-open && touch.has-hover;"
        ),
        "the message action bar's hover gate must exclude touch platforms"
    );
    assert!(
        item_src.contains("if root.is-hovered && !root.selection-mode: MessageActions {"),
        "the action bar is what that gate is for — if it stops reading \
         is-hovered, the gate is guarding nothing"
    );

    // A gate on `mobile` is only worth anything if `mobile` reaches the row.
    let list = include_str!("../../../ui/chat/message_list.slint");
    assert!(
        list.contains("mobile: root.mobile;"),
        "message_list must pass the touch flag down to each MessageItem"
    );
    let layout = include_str!("../../../ui/chat/chat_layout.slint");
    assert!(
        layout.contains("mobile: root.mobile;"),
        "chat_layout must pass the touch flag down to the message list"
    );
}

// ============================================================================
// FOLDERS (custom sections). Everything below was either dead or silently
// broken before: `pin_conversation` existed in core with no UI path at all,
// `reorder_sections` had zero callers, folders sorted by filing order forever,
// a foldered channel rendered in BOTH the folder and the Channels list, and
// the folder badges were frozen from app launch.
// ============================================================================

/// A pinned conversation had no route from the UI to core: `pin_conversation`
/// (client/conversation) existed with no Slint callback and no handler.
///
///  L1 (DYNAMIC): the callback exists on MainWindow and the real handler runs.
///  L2 (STATIC, Rust): the handler reaches `set_conversation_pinned` on core.
///  L2 (STATIC, Slint): the conversation menu carries the entry that fires it,
///    and its label reflects the current pin state.
#[test]
fn pin_conversation_reaches_core_from_the_sidebar_menu() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::sidebar::wire(&w, &client);

    // Must not panic: the persist runs on tokio, which this harness does not pump.
    w.global::<chatter_ui::SidebarPane>()
        .invoke_set_conversation_pinned("00000000-0000-0000-0000-000000000001".into(), true);

    // L2 static (Rust): the handler is not a Slint-only bool.
    let src = include_str!("../src/bin_ui/features/sidebar/sections.rs");
    let idx = src
        .find("on_set_conversation_pinned")
        .expect("pin handler present");
    assert!(
        src[idx..].contains(".set_conversation_pinned("),
        "the pin entry must call ChatterClient::set_conversation_pinned"
    );

    // L2 static (Slint): the menu item, and the flag the label depends on.
    let menu = include_str!("../../../ui/sidebar/section_context_menu.slint");
    assert!(
        menu.contains("root.set-pinned(root.conversation-id, !root.is-pinned)"),
        "the conversation menu must carry a Pin/Unpin entry firing set-pinned"
    );
    assert!(
        menu.contains(r#"label: root.is-pinned ? @tr("Unpin") : @tr("Pin to top")"#),
        "the entry must name the action it will actually perform"
    );
    let pane = include_str!("../../../ui/app_sidebar_pane.slint");
    assert!(
        pane.contains("root.ctx-menu-is-pinned = row.is-pinned;"),
        "a card row must carry its pin state into the context menu"
    );
    // Both sidebar rendering paths must reach those assignments, not just the helper.
    let sidebar = include_str!("../../../ui/sidebar/sidebar.slint");
    assert!(
        sidebar.contains("SidebarPane.ctx-menu-is-pinned = row.is-pinned;"),
        "loose rows must carry their pin state into the context menu"
    );
    assert!(
        sidebar.contains("root.card-row-menu(row, card.id, x, y, row-y);"),
        "card rows must open the menu through card-row-menu"
    );
    assert!(
        sidebar.contains("SidebarPane.anchor-card-row-menu(row, card-id, x, y,"),
        "card-row-menu must anchor through the pane helper that sets the pin state"
    );
}

/// Pin state is settings-backed and local-only. This proves the round trip
/// through core (no UI involved) and that unpinning clears the set rather than
/// leaving a `false` behind.
#[test]
fn pinning_round_trips_through_core_and_is_local_only() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");

    let id = "11111111-1111-1111-1111-111111111111";
    assert!(
        !client.is_conversation_pinned(id),
        "nothing is pinned by default"
    );

    assert!(client.set_conversation_pinned(id, true));
    assert!(
        client.is_conversation_pinned(id),
        "the pin must survive the write"
    );
    assert!(
        client.pinned_conversation_ids().contains(id),
        "the bulk query the lists use must see the same pin as the single lookup"
    );

    assert!(client.set_conversation_pinned(id, false));
    assert!(!client.is_conversation_pinned(id));
    assert!(
        !client.pinned_conversation_ids().contains(id),
        "unpinning must remove the id from the set, not store a false"
    );
}

/// `reorder_sections` (section_service.rs) was fully implemented with ZERO
/// callers — the back half of a drag-to-reorder nobody finished.
///
/// Deliberately NOT drag-and-drop: there is no DropArea anywhere in `ui/`, and
/// dragging a row inside a scrolling list is the worst gesture to debut on a
/// phone. Move up / move down rides the press-and-hold menu that already exists.
#[test]
fn folder_reorder_is_wired_and_reaches_reorder_sections() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::sidebar::wire(&w, &client);

    w.global::<chatter_ui::SidebarPane>()
        .invoke_move_section("00000000-0000-0000-0000-000000000001".into(), -1);

    let src = include_str!("../src/bin_ui/features/sidebar/sections.rs");
    let idx = src
        .find("on_move_section")
        .expect("move-section handler present");
    assert!(
        src[idx..].contains(".move_section("),
        "the folder menu's Move up/down must reach ChatterClient::move_section"
    );

    // The core method is what finally calls the orphaned reorder.
    let core = include_str!("../../chatter-core/src/services/section_service.rs");
    let core_idx = core
        .find("pub fn move_section")
        .expect("move_section in core");
    assert!(
        core[core_idx..].contains("self.reorder_sections(&ids)"),
        "move_section must be the caller reorder_sections never had"
    );

    let menu = include_str!("../../../ui/sidebar/section_context_menu.slint");
    assert!(
        menu.contains("root.move-section(root.section-id, -1)")
            && menu.contains("root.move-section(root.section-id, 1)"),
        "the folder header menu must offer both directions"
    );
}

/// Folders sorted by `added_at ASC` forever, so filing a channel into one
/// silently swapped it from MRU to filing order. Order is now a per-folder
/// choice, defaulting to Recent so a folder matches the list it came from.
#[test]
fn folder_sort_mode_reaches_core_and_defaults_to_recent() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::sidebar::wire(&w, &client);

    // L1 dynamic through core: a new folder is Recent, and the mode persists.
    let section = client
        .create_section("Work", "\u{1F4C1}", None)
        .expect("create_section");
    assert_eq!(
        section.sort_mode,
        chatter_core::domain::section::SectionSortMode::Recent,
        "a new folder must sort like the rest of the sidebar, not by filing order"
    );

    client
        .set_section_sort_mode(
            &section.id,
            chatter_core::domain::section::SectionSortMode::Alphabetical,
        )
        .expect("set_section_sort_mode");
    let reloaded = client
        .list_sections_with_conversations()
        .expect("list sections");
    assert_eq!(
        reloaded[0].sort_mode,
        chatter_core::domain::section::SectionSortMode::Alphabetical,
        "the sort mode must survive a reload (migration v062 column)"
    );

    // L1 dynamic through the UI callback.
    w.global::<chatter_ui::SidebarPane>()
        .invoke_set_section_sort_mode(section.id.to_string().into(), "unread".into());

    let src = include_str!("../src/bin_ui/features/sidebar/sections.rs");
    let idx = src
        .find("on_set_section_sort_mode")
        .expect("sort-mode handler present");
    assert!(
        src[idx..].contains(".set_section_sort_mode("),
        "the sort picker must reach ChatterClient::set_section_sort_mode"
    );

    let menu = include_str!("../../../ui/sidebar/section_context_menu.slint");
    for mode in ["recent", "unread", "alphabetical"] {
        assert!(
            menu.contains(&format!(r#"root.set-sort-mode(root.section-id, "{mode}")"#)),
            "the folder menu must offer the {mode} sort"
        );
    }
}

/// A channel filed into a folder used to render in BOTH the folder and the
/// Channels list: `sidebar_channels` never excluded sectioned conversations,
/// and `all_sectioned_conversation_ids` / `is_in_section` — written for exactly
/// this — had zero callers.
#[test]
fn foldered_conversations_are_excluded_from_the_loose_lists() {
    let core = include_str!("../../chatter-core/src/client/sidebar.rs");
    let idx = core
        .find("pub fn sidebar_channels")
        .expect("sidebar_channels present");
    let (body, _) = core[idx..]
        .split_once("\n    }\n")
        .expect("sidebar_channels closing brace present");
    assert!(
        body.contains("all_sectioned_conversation_ids"),
        "sidebar_channels must drop conversations that live in a folder"
    );
    assert!(
        body.contains("sort_pinned_first"),
        "sidebar_channels must put pinned channels first — ordering is core's job"
    );

    let messaging = include_str!("../../chatter-core/src/client/messaging/sidebar.rs");
    let dm_idx = messaging
        .find("fn finish_dm_sidebar")
        .expect("finish_dm_sidebar present");
    let (dm_body, _) = messaging[dm_idx..]
        .split_once("\n    }\n")
        .expect("finish_dm_sidebar closing brace present");
    assert!(
        dm_body.contains("all_sectioned_conversation_ids") && dm_body.contains("is_pinned"),
        "the DM sidebar must apply the same folder exclusion and pin order"
    );
}

/// `load_sections` ran once at startup and `refresh_sections_ui` only fired
/// after a folder MUTATION, so both the per-conversation badge and the header
/// aggregate were frozen from app launch. The aggregate was also an N+1 (one
/// `get_conversation` per membership), which is why it could not be refreshed
/// on a hot path — that is now a single unified-conversation query.
#[test]
fn folder_badges_refresh_on_message_arrival_and_on_read() {
    // Since 04ab835e a foldered row is refreshed incrementally: the preview
    // update finds the key in the folder index and re-reads that one member.
    let sidebar = include_str!("../src/bin_ui/features/sidebar/mod.rs");
    let idx = sidebar
        .find("pub(crate) fn update_sidebar_preview")
        .expect("update_sidebar_preview present");
    assert!(
        sidebar[idx..].contains("update_sidebar_row(window, ui_ctx, conversation"),
        "update_sidebar_preview must route through update_sidebar_row"
    );
    let row = &sidebar[sidebar
        .find("fn update_sidebar_row")
        .expect("update_sidebar_row")..];
    assert!(
        row[..row.find("\n}\n").unwrap()]
            .contains("sections::refresh_member(window, ui_ctx, &key)"),
        "every sent and received message funnels through update_sidebar_preview; \
         the folder badges must be rebuilt there or they stay frozen from launch"
    );

    let channel = include_str!("../src/bin_ui/features/chat/open/channel.rs");
    let read_idx = channel
        .find("mark_read_local()")
        .expect("mark_read_local present");
    assert!(
        channel[read_idx..].contains("refresh_section_badges"),
        "reading a foldered channel must clear its folder badge too"
    );

    // The DM path had no mark-as-read at all: the badge is rebuilt from
    // `messages.is_read`, so opening a DM cleared the Slint model and nothing
    // else — the count came straight back on the next refresh and after every
    // restart.
    let dm = include_str!("../src/bin_ui/features/chat/open/dm.rs");
    let dm_read_idx = dm
        .find("mark_read_local()")
        .expect("selecting a DM must mark it read in core, not just zero the sidebar model");
    assert!(
        dm[dm_read_idx..].contains("refresh_section_badges"),
        "reading a foldered DM must clear its folder badge too"
    );

    // The N+1 that made this impossible is gone.
    let core = include_str!("../../chatter-core/src/services/section_service.rs");
    let list_idx = core
        .find("pub fn list_sections_with_conversations")
        .expect("list_sections_with_conversations present");
    let body = &core[list_idx..list_idx + 2500];
    // Two batched reads (names, then unread/activity stats), never one per membership.
    assert!(
        body.contains("self.conversation_repo.conversation_names()?")
            && body.contains("self.conversation_repo.conversation_stats()?"),
        "folder metadata must come from ONE unified-conversation query, not a \
         get_conversation per membership"
    );
    assert!(
        !body.contains("self.conversation_repo.get_conversation("),
        "the per-membership get_conversation N+1 must not come back"
    );
}

/// Section cards reuse the touch-sized rows and headers in the phone list.
#[test]
fn folder_ui_sizes_up_for_touch() {
    let sidebar = include_str!("../../../ui/sidebar/sidebar.slint");
    let card = sidebar
        .find("SectionCard {")
        .expect("expanded sidebar uses section cards");
    assert!(
        sidebar[card..]
            .lines()
            .take(8)
            .any(|line| line.contains("touch: root.touch")),
        "a tablet must pass touch sizing to its section cards"
    );
    let section = include_str!("../../../ui/sidebar/section_card.slint");
    assert!(
        section.contains("root.mobile-mode ? Spacing.touch-target-min")
            && section.matches("mobile-mode: root.touch;").count() >= 2,
        "the section header and its chat rows must use touch sizes"
    );
    let menu = include_str!("../../../ui/sidebar/section_context_menu.slint");
    assert!(
        menu.contains("root.rename-section(root.section-id)"),
        "the touch menu must retain Rename"
    );
}

/// FOUND ON DEVICE: press-and-hold on a folder header collapsed the folder and
/// never opened the menu. The header had TWO pointer surfaces — a full-size
/// `HoldArea` and, declared after it, a `TouchArea` over the name whose
/// `clicked` toggled expansion. The later one wins the grab, so the hold timer
/// was cancelled every time and every folder action was unreachable on touch.
///
/// One surface, both gestures. This is the exact trap `HoldArea`'s own comment
/// warns about ("replaces the row's TouchArea rather than nesting inside it").
#[test]
fn folder_header_has_one_pointer_surface_not_two() {
    let list = include_str!("../../../ui/sidebar/section_card.slint");
    let start = list
        .find("component SectionHeader")
        .expect("SectionHeader present");
    let end = list[start..]
        .find("export component SectionCard")
        .map(|i| start + i)
        .unwrap_or(list.len());
    let header = &list[start..end];

    assert!(
        header.contains("if (!self.hold-fired) { root.toggle-expanded(); }"),
        "the header's tap-to-toggle must hang off the HoldArea, guarded by \
         hold-fired so the release of a hold is not also read as a tap"
    );
    assert!(
        !header.contains("clicked => { root.toggle-expanded(); }"),
        "a second TouchArea whose clicked toggles expansion steals the pointer \
         grab from the HoldArea — that is what made the folder menu unreachable \
         on touch (verified on an S25 Ultra: the hold just collapsed the folder)"
    );
}

/// Filing a DM into a folder made it impossible to open.
///
/// `wire_dm_selected` answered "is this anon, and who is the peer" by scanning
/// the `dm_conversations` Slint model — and a foldered DM is deliberately
/// REMOVED from that model (it renders inside the folder instead). The scan
/// came back empty, so no `ActiveConversation` was committed, the loader bailed
/// with "Could not determine peer ID", and the row opened into nothing while
/// every send silently dropped. The lookup lives in core now, where folder
/// membership is irrelevant.
#[test]
fn a_foldered_dm_still_resolves_to_its_conversation() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");

    let peer = "22222222-2222-2222-2222-222222222222";
    let section = client
        .create_section("Work", "\u{1F4C1}", None)
        .expect("create_section");
    client
        .move_conversation_to_section(
            peer,
            chatter_core::domain::message::ConversationType::ServerDm,
            &section.id,
        )
        .expect("move_conversation_to_section");

    // The loose DM list drops the row ...
    assert!(
        client.sidebar_rows().iter().all(|d| d.id.as_str() != peer),
        "a foldered DM must not also render loose"
    );
    // ... and opening it must still work.
    match client.resolve_dm_conversation(peer) {
        Some(chatter_core::state::ActiveConversation::ServerDm { peer_id }) => {
            assert_eq!(peer_id.to_string(), peer);
        }
        other => panic!("a foldered DM must still resolve to its peer, got {other:?}"),
    }

    // L2 static: the handler asks core instead of the model it just emptied.
    let src = include_str!("../src/bin_ui/features/chat/open/dm.rs");
    assert!(
        src.contains("resolve_dm_conversation"),
        "DM selection must resolve the conversation through core"
    );
    assert!(
        !src.contains("get_chat_rows()"),
        "DM selection must not scan the sidebar model — foldered rows are not in it"
    );
}

/// A folder was a way around Anon Mode.
///
/// The loose lists are mode-exclusive: `sidebar_channels` returns nothing and
/// `list_dm_sidebar` drops friend DMs while the shield is on. Folders ignored
/// all of it, so an identified channel filed into "Work" stayed on screen — and
/// stayed clickable — in anon mode.
#[test]
fn folders_hide_identified_conversations_while_anon_mode_is_on() {
    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");

    let channel = "33333333-3333-3333-3333-333333333333";
    // Seed a backing `channels` row: `list_sections_with_conversations` prunes
    // orphaned folder entries whose channel no longer exists (C-16).
    let channel_id: chatter_core::domain::ids::ChannelId = channel.parse().expect("valid uuid");
    let db_path = chatter_core::system::Directories::with_base_dir(tmp.path().to_path_buf())
        .expect("directories")
        .database_path();
    let db = std::sync::Arc::new(
        chatter_core::testing::storage::Database::open(&db_path, "ui-wiring-harness-passphrase")
            .expect("open fixture db"),
    );
    let row = chatter_core::domain::channel::Channel::new(
        channel_id,
        "Work Channel".into(),
        chatter_core::domain::ChannelType::Public,
        chatter_core::domain::ids::UserId::new(),
    );
    chatter_core::testing::storage::repositories::channel_repo::ChannelRepository::new(db)
        .insert(&row)
        .expect("insert channel fixture");
    let section = client
        .create_section("Work", "\u{1F4C1}", None)
        .expect("create_section");
    client
        .move_conversation_to_section(
            channel,
            chatter_core::domain::message::ConversationType::Channel,
            &section.id,
        )
        .expect("move_conversation_to_section");

    let listed = client
        .list_sections_with_conversations()
        .expect("list sections");
    assert_eq!(
        listed[0].conversations.len(),
        1,
        "the folder holds the channel"
    );

    client.testing_set_anon_mode_for_visibility(true);
    assert!(
        client.anon_mode_enabled(),
        "the folder must be read with Shield on"
    );
    let hidden = client
        .list_sections_with_conversations()
        .expect("list sections");
    assert!(
        hidden[0].conversations.is_empty(),
        "an identified channel must not surface through a folder in anon mode"
    );
    assert_eq!(
        hidden[0].unread_count, 0,
        "the aggregate badge must count what the folder actually shows"
    );
}

/// A private group filed into a folder rendered TWICE, and stayed doubled after
/// a restart: `list_anon_groups` had no folder filter (the one sidebar list that
/// never got the `sidebar_channels` treatment) and no folder mutation redrew the
/// loose group list at all.
#[test]
fn foldered_private_groups_leave_the_loose_list() {
    let core = include_str!("../../chatter-core/src/client/anon_group.rs");
    let idx = core
        .find("pub fn sidebar_private_groups")
        .expect("sidebar_private_groups present");
    assert!(
        core[idx..].contains("all_sectioned_conversation_ids"),
        "the loose private-group list must drop groups that live in a folder"
    );

    let rows = include_str!("../../chatter-core/src/client/messaging/sidebar.rs");
    // sidebar_rows filters archived rows out of sidebar_rows_unfiltered,
    // which builds the rows.
    assert!(
        compact_function(rows, "pub fn sidebar_rows(")
            .contains("self.sidebar_rows_unfiltered().into_iter()"),
        "sidebar_rows must build from sidebar_rows_unfiltered"
    );
    assert!(
        compact_function(rows, "fn sidebar_rows_unfiltered(")
            .contains("letgroups=self.sidebar_private_groups();"),
        "the chat list's group rows must come from the folder-aware core list"
    );

    // Every folder mutation rebuilds the whole chat list, groups included.
    let sections = include_str!("../src/bin_ui/features/sidebar/sections.rs");
    assert!(
        sections.contains("super::rebuild_chat_list("),
        "filing a group into a folder must redraw the chat list too"
    );
}

/// FX3 (owner 2026-09-26): the chat list is ONE list — DMs, channels and
/// private groups interleaved by activity, pinned first (Signal/Telegram). It
/// used to be a DM block above a channel block, so a channel with newer
/// activity never rose above a DM. Core orders it; a live message moves its
/// row to the top of the unpinned rows — never above a pin, which the old
/// per-list `insert(0, ..)` did — and every other row keeps its badge.
#[test]
fn chat_list_is_one_list_by_activity_with_pins_first() {
    use chatter_core::domain::message::ConversationType as CT;
    use chatter_core::ui::sidebar_data::{ChatRowSendData, order_chat_rows};
    use chatter_ui::bin_ui::converters::ChatRowExt;
    use slint::Model;

    const DM: &str = "11111111-1111-1111-1111-111111111111";
    const PINNED: &str = "22222222-2222-2222-2222-222222222222";
    const CHANNEL: &str = "33333333-3333-3333-3333-333333333333";
    const OLD: &str = "44444444-4444-4444-4444-444444444444";
    let row = |id: &str, kind: CT, at: i64, pinned: bool, unread: u32| {
        let mut r = ChatRowSendData::new(kind, id, id);
        r.last_activity = chrono::DateTime::from_timestamp(at, 0);
        r.is_pinned = pinned;
        r.unread_count = unread;
        r
    };
    let mut rows = vec![
        row(DM, CT::ServerDm, 20, false, 2),
        row(OLD, CT::AnonGroup, 5, false, 0),
        row(PINNED, CT::ServerDm, 1, true, 0),
        row(CHANNEL, CT::Channel, 30, false, 0),
    ];
    order_chat_rows(&mut rows);
    let ids: Vec<_> = rows.iter().map(|r| r.id.clone()).collect();
    assert_eq!(
        ids,
        [PINNED, CHANNEL, DM, OLD],
        "pinned first, then a newer channel above an older DM"
    );

    no_keyring();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _guard = rt.enter();
    let tmp = tempfile::tempdir().unwrap();
    let client = std::sync::Arc::new(
        chatter_core::client::ChatterClient::builder()
            .data_dir(tmp.path().to_string_lossy().to_string())
            .build()
            .expect("offline ChatterClient::build"),
    );
    let w = boot();
    let slint_rows: Vec<_> = rows.into_iter().map(|r| r.to_slint()).collect();
    w.global::<chatter_ui::SidebarPane>()
        .set_chat_rows(slint::ModelRc::new(slint::VecModel::from(slint_rows)));

    // A message lands in the oldest conversation, a private group.
    chatter_ui::bin_ui::features::sidebar::apply_received_to_sidebar(
        &w,
        &client,
        chatter_core::state::ActiveConversation::AnonGroup(OLD.parse().unwrap()),
        "hello",
        "12:00",
        chatter_core::client::UnreadBadges { row: 1, total: 2 },
        0,
    );
    let model = w.global::<chatter_ui::SidebarPane>().get_chat_rows();
    let ids: Vec<String> = model
        .iter()
        .map(|r| r.conversation_id.to_string())
        .collect();
    assert_eq!(
        ids,
        [PINNED, OLD, CHANNEL, DM],
        "the row moves to the top of the unpinned rows, not above the pin"
    );
    let moved = model.row_data(1).unwrap();
    assert_eq!(
        (moved.last_message.as_str(), moved.unread_count),
        ("hello", 1)
    );
    assert_eq!(
        model.row_data(3).unwrap().unread_count,
        2,
        "other rows keep their unread counts"
    );
}

/// A channel row in the sidebar showed the channel name and nothing else, while
/// the DM row beside it showed a preview and a time. The struct had carried
/// `last-message`/`timestamp` the whole time — three separate links were cut:
/// the converter hardcoded both to empty, `ChannelList` never forwarded them,
/// and `ChannelListItem` had no second line to put them on. The private-group
/// row had the last of those three (`timestamp` in, never rendered).
#[test]
fn channel_and_group_rows_show_their_latest_activity() {
    // 1. Population — core composes it, for every row kind, so they cannot
    // drift. A channel's messages live under `Channel::conversation_type()` —
    // `AnonGroup` for an encrypted channel, which is the default — so the
    // bucket is derived from the channel, never hardcoded `Channel` (an empty
    // bucket renders the row as a bare name). See
    // `integration_message_storage.rs` for the storage-level proof.
    let core = include_str!("../../chatter-core/src/client/messaging/sidebar.rs");
    assert!(
        // Read from the batched sidebar projection, keyed by the channel's bucket.
        compact_function(core, "fn channel_row(")
            .contains("projection.latest.get(&(id.clone(),channel.conversation_type()))"),
        "a channel row's preview must come from the channel's own bucket"
    );
    assert!(
        compact_function(core, "fn private_group_row(").contains("sidebar_activity("),
        "private-group rows must take core's preview wording"
    );

    // 2. Forwarding — the row must hand each visual what it was given.
    let list = include_str!("../../../ui/sidebar/chat_list.slint");
    for prop in [
        "last-message: root.data.last-message",
        "timestamp: root.data.timestamp",
        "is-typing: root.data.is-typing",
    ] {
        assert_eq!(
            list.matches(prop).count(),
            3,
            "ChatRow must forward `{prop}` to all three row visuals"
        );
    }

    // 3. Markup — the second line and the right-hand column exist on both rows.
    let channel_row = include_str!("../../../ui/sidebar/channel_list_item.slint");
    assert!(
        channel_row.contains("text: root.last-message;")
            && channel_row.contains("text: root.timestamp;"),
        "the channel row must render the preview and the timestamp"
    );
    assert_eq!(
        list.matches("typing-text: root.data.typing-text;").count(),
        2
    );
    let group_row = include_str!("../../../ui/sidebar/private_group_list_item.slint");
    assert!(
        group_row.contains("text: root.timestamp;"),
        "the private-group row declared `timestamp` but never rendered it"
    );

    for row in [channel_row, group_row] {
        assert!(squash(row).contains(
            r#"if root.is-typing: Text { text: root.typing-text != "" ? root.typing-text : @tr("typing");"#
        ));
    }

    // 4. Match the conversation only. A regular DM's id is already the peer id.
    let typing = include_str!("../src/bin_ui/features/auth/initial_data.rs");
    let t_idx = typing
        .find("pub fn update_sidebar_typing")
        .expect("update_sidebar_typing present");
    let t_body = block_around(typing, t_idx + typing[t_idx..].find('{').unwrap() + 1, 1);
    assert!(
        t_body.contains("row.conversation_id.as_str() == id")
            && t_body.contains("row.is_typing = is_typing;")
            && t_body.contains("row.typing_text = text.into();"),
        "a typing event must update a channel or group row too, not only a DM row"
    );
}

// ============================================================================
// PEER IDENTITY CHANGE — the prompt and the accept.
//
// Detection of a changed peer identity key has worked for a while: the change
// is parked in `pending_identity_changes` and every send path refuses while it
// is there. It had ZERO production callers on the resolution side, so from the
// user's seat nothing was fixed — the conversation was dead and the only route
// out was clearing app data. These tests exist to keep it reachable.
// ============================================================================

/// Park an identity change for `peer` in the SAME database the offline client
/// opened, through the real `KeyStore` write the receive paths use.
///
/// A second SQLCipher connection rather than the client's own: `KeyStore`
/// access on `ChatterClient` is gated behind `chatter-core/testing`, and the UI
/// suites run without it (`--features chatter-core/dev-trust-root`). Both
/// handles hold the same file with the same passphrase, and this writes one row
/// before the assertions read it back through the façade.
///
/// The key is a well-formed Curve25519 identity key — type byte `0x05` then 32
/// bytes — because `accept_peer_identity_change` runs `IdentityKey::decode`
/// BEFORE pinning, on purpose: a malformed key would turn every later message
/// from the peer into a decode error, a worse wedge than the one being cleared.
fn park_identity_change(data_dir: &std::path::Path, peer: &str, source: &str) -> Vec<u8> {
    let db_path = chatter_core::system::Directories::with_base_dir(data_dir.to_path_buf())
        .expect("Directories::with_base_dir")
        .database_path();
    let db = std::sync::Arc::new(
        chatter_core::testing::storage::Database::open(&db_path, "ui-wiring-harness-passphrase")
            .expect("open the client's database a second time"),
    );
    let key_store = chatter_core::testing::storage::KeyStore::new(db);

    let mut new_identity_key = vec![0x05u8];
    new_identity_key.extend_from_slice(&[0x42u8; 32]);

    key_store
        .record_pending_identity_change(peer, &new_identity_key, source, 1)
        .expect("park the identity change");
    new_identity_key
}

/// Build an offline client wired with the REAL chat callbacks, with a server DM
/// open, so `identity-change-accept-clicked` has a peer to act on.
fn wired_dm_open(
    peer: chatter_core::domain::ids::UserId,
) -> (
    tempfile::TempDir,
    std::sync::Arc<chatter_core::client::ChatterClient>,
    MainWindow,
) {
    no_keyring();
    let rt = enter_test_rt();
    let tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::chat::wire(&w, &client);
    // The accept handler reads the peer from the ACTIVE conversation, never
    // from the callback, so the key it pins always belongs to the conversation
    // the prompt was drawn in.
    client.select_conversation(chatter_core::state::ActiveConversation::ServerDm { peer_id: peer });
    (tmp, client, w)
}

/// THE test this whole change exists for: the Accept button reaches
/// `SignalService::accept_peer_identity_change` and actually unwedges the
/// conversation.
///
/// Asserted through the façade, not through a spy, so a handler that merely hid
/// the bar would fail: after the click the parked change must be GONE, which
/// only the core transaction (pin the new key, clear the stale verification,
/// drop every session, delete the parked row) can do.
#[test]
fn identity_change_accept_reaches_core_and_clears_the_pending_change() {
    let peer = chatter_core::domain::ids::UserId::new();
    let (tmp, client, w) = wired_dm_open(peer);

    // Nothing wrong yet: no prompt, and the façade agrees.
    assert_eq!(
        client.pending_identity_change(&peer).unwrap(),
        None,
        "precondition: a fresh client must have no parked identity change"
    );

    park_identity_change(tmp.path(), &peer.to_string(), "sender_certificate");

    // Core now reports the wedge, and it is attributed (sealed sender).
    assert_eq!(
        client.pending_identity_change(&peer).unwrap(),
        Some(true),
        "the parked change must be visible through the façade the UI reads"
    );

    // The prompt the user actually sees, refreshed exactly as the DM open path
    // and the PeerIdentityChanged event do it.
    chatter_ui::bin_ui::features::chat::identity_change::refresh(&w, &client, &peer);
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_identity_change_visible(),
        "a parked identity change must raise the in-conversation prompt"
    );
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_identity_change_attributed(),
        "a sealed-sender change is cryptographically attributed"
    );
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_identity_change_title()
            .is_empty()
            && !w
                .global::<chatter_ui::ChatPane>()
                .get_identity_change_detail()
                .is_empty(),
        "the prompt must carry core's wording, not an empty bar"
    );

    // Fire the exact callback the Accept button invokes.
    w.global::<chatter_ui::ChatPane>()
        .invoke_identity_change_accept_clicked();

    // THE assertion: core ran the accept transaction. A UI-only stub cannot
    // make this true.
    assert_eq!(
        client.pending_identity_change(&peer).unwrap(),
        None,
        "Accept did NOT reach core — the change is still parked, so the \
         conversation is still wedged in both directions and the button is a lie"
    );
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_identity_change_visible(),
        "the prompt must come down once the change has been accepted"
    );
    assert!(
        w.get_toast_visible(),
        "accepting must confirm itself — a bar that \
        merely disappears does not distinguish 'accepted' from 'did nothing'"
    );
}

/// A server-claimed change must NOT be presented as though the peer had been
/// cryptographically attributed. `IdentityChangeSource::is_authenticated`
/// exists for exactly this, and collapsing the two would let a malicious server
/// launder its own key change through the user's trust in the peer's name.
#[test]
fn a_server_claimed_identity_change_is_not_presented_as_attributed() {
    let peer = chatter_core::domain::ids::UserId::new();
    let (tmp, client, w) = wired_dm_open(peer);

    park_identity_change(tmp.path(), &peer.to_string(), "server_claimed");

    assert_eq!(
        client.pending_identity_change(&peer).unwrap(),
        Some(false),
        "an identified-sender change is asserted by the server and proved by nobody"
    );

    chatter_ui::bin_ui::features::chat::identity_change::refresh(&w, &client, &peer);
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_identity_change_visible(),
        "it must still be surfaced"
    );
    assert!(
        !w.global::<chatter_ui::ChatPane>()
            .get_identity_change_attributed(),
        "the UI must not claim attribution the crypto never gave it"
    );

    // The peer's own display name resolves to their uuid on an offline client
    // with no profile row, so this also proves the unattributed copy does not
    // name them.
    let title = w
        .global::<chatter_ui::ChatPane>()
        .get_identity_change_title()
        .to_string();
    assert!(
        !title.contains(&peer.to_string()),
        "an unattributed change must not name the peer: the only thing that \
         named them was the server. Got: {title}"
    );
}

/// L2 static: the affordance exists, is wired to the callback, and cannot be
/// dismissed. A dismiss button here would leave the user with a DM that
/// silently refuses to send and no route back.
#[test]
fn the_identity_change_bar_is_wired_and_not_dismissable() {
    let bar = include_str!("../../../ui/chat/identity_change_bar.slint");
    assert!(
        bar.contains("root.accept-clicked()"),
        "the Accept control must fire accept-clicked"
    );
    assert!(
        bar.contains(r#"accessible-role: button"#)
            && bar.contains("accessible-label: root.accept-text"),
        "the control that pins a new identity key must be reachable by \
         assistive tech and must say what it does"
    );
    // No dismiss AFFORDANCE. Matched against declarations rather than the raw
    // text, because the file's own header comment explains why it has none.
    assert!(
        !bar.contains("callback dismiss") && !bar.contains("-dismiss"),
        "the prompt is the only route back to a working conversation — a dismiss \
         control would leave the user with a DM that silently refuses to send"
    );
    assert!(
        bar.matches("TouchArea").count() == 1,
        "the only pointer surface in the bar must be Accept — a second one is \
         either a hidden dismiss or a mis-wire"
    );
    // Wording is core's, so the bar must not hardcode any of it.
    assert!(
        bar.contains("in property <string> title")
            && bar.contains("in property <string> detail")
            && bar.contains("in property <string> accept-text")
            && !bar.contains("@tr("),
        "title, detail and the button label must come in from chatter-core, not be written here"
    );

    let layout = include_str!("../../../ui/chat/chat_layout.slint");
    assert!(
        squash(layout).contains(concat!(
            "if root.identity-change-visible && (root.conversation-kind == ConversationKind.server-dm ",
            "|| root.conversation-kind == ConversationKind.anon-dm): IdentityChangeBar {"
        )),
        "the bar must render inside the conversation, gated on conversation-kind so a \
         prompt cannot survive a switch into a channel, group or mesh room"
    );
    // The whole chain, because a break at any hop leaves a button that
    // looks alive and reaches nothing:
    // IdentityChangeBar -> ChatLayout -> MainWindow (app.slint) -> Rust.
    assert!(
        layout.contains("root.identity-change-accept-clicked()"),
        "ChatLayout must forward the bar's accept-clicked onwards"
    );
    let app = include_str!("../../../ui/chat/app_conversation_layout.slint");
    let chat_pane = include_str!("../../../ui/app_chat_pane.slint");
    assert!(
        app.contains(
            "identity-change-accept-clicked => { root.identity-change-accept-clicked(); }"
        ),
        "the conversation layout must forward accept-clicked from ChatLayout"
    );
    assert!(
        chat_pane.contains("callback identity-change-accept-clicked();"),
        "ChatPane must declare the callback, or there is no \
         `on_identity_change_accept_clicked` for Rust to wire"
    );
}

/// The send-side toast must stop telling the user to retry something that
/// cannot succeed. `ensure_session` refuses for as long as the change is
/// parked, so "Encryption failed — try again" is advice to loop forever.
#[test]
fn the_send_toast_points_at_the_identity_change_instead_of_saying_retry() {
    use chatter_core::testing::services::message::MessageError;

    let peer = chatter_core::domain::ids::UserId::new();
    let (_tmp, client, _w) = wired_dm_open(peer);

    let err = chatter_core::testing::services::gateway::SendError::Message(
        MessageError::RecipientIdentityChanged {
            peer_id: peer.to_string(),
        },
    );
    let msg = client.format_send_error(&err, "send");

    assert!(
        !msg.to_lowercase().contains("try again"),
        "retrying cannot ever succeed here — only accepting the new key can. Got: {msg}"
    );
    assert!(
        msg.to_lowercase().contains("safety number"),
        "the toast must point at the identity change, which is the thing the \
         user can actually act on. Got: {msg}"
    );
}

/// Opening a conversation marks it read, and that write is what destroys the
/// unread boundary. So each open path must take the anchor *from*
/// `mark_as_read` — the one call that still sees it — and hand it to the list.
/// Ask core for the boundary anywhere after that and it truthfully answers
/// "nothing unread": the chat then silently always opens at the bottom, which
/// is exactly the bug this replaced and is invisible in every screenshot.
#[test]
fn conversation_open_anchors_on_the_unread_boundary() {
    for (name, src) in [
        (
            "channel",
            include_str!("../src/bin_ui/features/chat/open/channel.rs"),
        ),
        ("dm", include_str!("../src/bin_ui/features/chat/open/dm.rs")),
        (
            "private_group",
            include_str!("../src/bin_ui/features/chat/open/private_group.rs"),
        ),
    ] {
        // `mark_as_read`, or its local half `mark_read_local` when the open
        // receipts the page it loads: core's `open_conversation` sends
        // `send_read_receipts_for_page` for an `Opening` page (asserted below).
        let read_idx = src
            .find("mark_read_local()")
            .or_else(|| src.find("mark_as_read()"))
            .unwrap_or_else(|| panic!("{name} open path must mark the conversation read"));
        if src[read_idx..].starts_with("mark_read_local()") {
            assert!(
                src.contains("PageAnchor::Opening(anchor)"),
                "{name}: mark_read_local sends no receipts; the open must load \
                 its page through open_conversation(PageAnchor::Opening) so core \
                 sends them"
            );
        }
        // The anchor is bound from the mark_as_read expression itself, not
        // fetched afterwards from a conversation that is now fully read.
        let bind = src[..read_idx]
            .rfind("let anchor")
            .unwrap_or_else(|| panic!("{name}: no `let anchor` before mark_as_read"));
        assert!(
            read_idx - bind < 300,
            "{name}: the unread anchor must be captured from mark_as_read's return \
             value — nothing else can still see the boundary"
        );
        assert!(
            src.contains("apply_unread_anchor"),
            "{name}: the captured anchor must reach the message list, or the \
             conversation still opens wherever the last one was scrolled to"
        );
    }

    // ...and core does send them, for the page an open shows only.
    let core_open = include_str!("../../chatter-core/src/client/messaging/open.rs");
    let receipts = core_open
        .find(".send_read_receipts_for_page(&messages)")
        .expect("open_conversation must receipt the page it loads");
    let gate = core_open[..receipts]
        .rfind("if opening")
        .expect("receipts must be gated on an Opening anchor");
    assert!(
        receipts - gate < 400,
        "the receipt send must sit inside the `if opening` gate, or history \
         paging would receipt pages the user never opened"
    );

    // Core owns which row the boundary is; the UI only forwards the number.
    let open = include_str!("../src/bin_ui/features/chat/open/mod.rs");
    assert!(
        open.contains("page.unread_index") && !open.contains("divider_index"),
        "the index must come from chatter-core's ConversationPage, not be \
         recomputed in the presentation layer"
    );
    assert!(
        open.contains("set_is_at_bottom(page.unread_index.is_none())"),
        "is_at_bottom is sticky across conversations; the open has to reset it or \
         a chat left scrolled up decides where the next one opens"
    );

    // The list has to actually consume it, all the way down the alias chain.
    let list = include_str!("../../../ui/chat/message_list.slint");
    assert!(
        list.contains("in-out property <int> unread-index"),
        "MessageList must expose the open position"
    );
    // The divider and pill are their own components since d97fe91d.
    assert!(
        list.contains("if idx == root.unread-index: UnreadDivider {")
            && include_str!("../../../ui/chat/message_row_separators.slint")
                .contains("Unread messages"),
        "MessageList must draw the unread divider at the boundary"
    );
    assert!(
        list.contains("MessageScrollPill {")
            && include_str!("../../../ui/chat/message_list_overlays.slint")
                .contains("new messages"),
        "MessageList must offer the jump-to-newest pill with its count"
    );
    // Rows are created on demand by Slint's ListView runtime, which the
    // compiler enables only for a `for` whose parent element is named
    // `ListView` with the visible-*/viewport-* length properties. Lose that
    // name and every row of the conversation is instantiated and walked on
    // every frame again (the 10-20 fps phone scroll this replaced).
    assert!(
        list.contains("component ListView inherits Flickable")
            && list.contains("out property <length> visible-height")
            && list.contains("list := ListView {"),
        "MessageList must keep its rows behind the ListView runtime"
    );
    // That runtime rewrites viewport-y after every layout pass; an animation
    // on it would be cancelled mid-flight and fight the fling.
    assert!(
        !list.contains("animate viewport-y"),
        "MessageList must not animate viewport-y"
    );
    let layout = include_str!("../../../ui/chat/chat_layout.slint");
    assert!(
        layout.contains("unread-index <=> root.unread-index"),
        "ChatLayout must forward the open position to MessageList"
    );
    let app = include_str!("../../../ui/chat/app_conversation_layout.slint");
    assert!(
        app.contains("unread-index <=> root.unread-index"),
        "the conversation layout must forward the open position to ChatLayout"
    );
    assert!(
        app.contains("is-at-bottom <=> root.is-at-bottom"),
        "the conversation layout must bind is-at-bottom to ChatLayout, or every set_is_at_bottom call \
         in Rust writes to a property nothing reads"
    );
}

// ============================================================================
// H4 (Consistency and Standards) + H3 (User Control and Freedom): DISMISSAL.
//
// "The close button in some places is on left, other on right, others it's X,
// others it's the back button." It was four spellings of one action — X
// top-right (the shared `Modal`), X top-left (Settings, compact), chevron
// top-left (Profile, mobile), a "Close" text button (Jarvis memory) — in three
// geometries (18-in-40px, 16-in-32px, 14-in-44px).
//
// The rule now lives in exactly one component,
// `ui/components/dismiss_button.slint`: a full-screen PAGE gets a back chevron
// on the leading edge (you pushed into it, you pop out of it — same as
// `chat_header.slint`), a centered DIALOG gets an X on the trailing edge, and
// never both. `Modal` applies it for every screen it wraps; the four screens
// that build their own header instantiate the same component.
//
// This test is what stops the drift coming back. It fails on the tree as it
// stood before this change with four "defines its own dismissal glyph"
// findings (settings_screen, user_profile, device_picker, thread_panel) and
// one "closeable but routes through neither" (jarvis_memory).

/// Every Slint screen that can present a dismissal control, paired with its
/// source. `ui/components/` is excluded on purpose: that is where the shared
/// control is DEFINED, and a toast or a search-field clear-X in there is not a
/// screen exit.
fn dismissable_screens() -> Vec<(String, String)> {
    let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
    let mut out = Vec::new();
    for dir in ["modals", "settings", "calls"] {
        let mut entries: Vec<_> = std::fs::read_dir(ui.join(dir))
            .unwrap_or_else(|e| panic!("read ui/{dir}: {e}"))
            .map(|e| e.expect("dir entry").path())
            .filter(|p| p.extension().is_some_and(|x| x == "slint"))
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned();
            let src = std::fs::read_to_string(&path).expect("read slint source");
            out.push((format!("ui/{dir}/{name}"), src));
        }
    }
    // The one screen outside those directories that owns a dismissal: a docked
    // side panel on a desktop, a full-width pushed page on a phone.
    let thread = ui.join("chat/thread_panel.slint");
    out.push((
        "ui/chat/thread_panel.slint".into(),
        std::fs::read_to_string(thread).expect("read thread_panel.slint"),
    ));
    out
}

#[test]
fn no_screen_defines_its_own_dismissal_glyph() {
    // The `\u{...}` escapes are the Unicode close glyphs: they are BOTH an
    // inconsistency and an Android bug — the font has no glyph, so they render
    // as a tofu box.
    const OWN_GLYPH: [&str; 4] = ["Icons.x", "Icons.chevron-left", "\\u{00D7}", "\\u{2715}"];
    // A screen is "dismissable" if it exposes any of these outward.
    const DISMISS_CALLBACK: [&str; 4] = [
        "callback close(",
        "callback closed(",
        "close-clicked",
        "close-settings",
    ];

    // Sections split out of a Modal screen (0466f692): their Cancel forwards
    // to the host's close, so the host's Modal is their dismissal.
    const MODAL_SECTIONS: [(&str, &str, &str); 1] = [(
        "ui/modals/join_channel_tab.slint",
        "JoinChannelTab {",
        "ui/modals/create_channel.slint",
    )];
    let screens = dismissable_screens();
    for (section, element, host) in MODAL_SECTIONS {
        let host_src = &screens
            .iter()
            .find(|(n, _)| n == host)
            .expect("modal host")
            .1;
        let at = host_src
            .find(element)
            .expect("host instantiates the section");
        assert!(
            host_src.contains("Modal {")
                && block_around(host_src, at + element.len(), 1)
                    .contains("close => { root.close(); }"),
            "{section} must close through {host}'s Modal"
        );
    }

    let mut findings = Vec::new();
    for (name, src) in screens {
        if MODAL_SECTIONS
            .iter()
            .any(|(section, _, _)| *section == name)
        {
            continue;
        }
        for needle in OWN_GLYPH {
            if src.contains(needle) {
                findings.push(format!(
                    "{name} draws its own dismissal glyph ({needle}) — use \
                     DismissButton from ui/components/dismiss_button.slint"
                ));
            }
        }
        if DISMISS_CALLBACK.iter().any(|c| src.contains(c))
            && !src.contains("DismissButton")
            && !src.contains("Modal {")
        {
            findings.push(format!(
                "{name} can be closed but routes through neither DismissButton \
                 nor Modal — its exit is a one-off"
            ));
        }
    }
    assert!(
        findings.is_empty(),
        "dismissal drifted:\n  {}",
        findings.join("\n  ")
    );
}

#[test]
fn dismissal_glyph_and_edge_follow_the_screen_shape() {
    let dismiss = include_str!("../../../ui/components/dismiss_button.slint");
    // The glyph is chosen by shape, in one expression, in one place.
    assert!(
        dismiss.contains("icon: root.back ? Icons.chevron-left : Icons.x;"),
        "DismissButton must pick chevron for a pushed page and X for a dialog"
    );
    // Its geometry is HeaderButton's, so a dismissal control is never a
    // different size from the rest of its header row.
    assert!(
        dismiss.contains("inherits HeaderButton"),
        "DismissButton must be a HeaderButton, not a second header geometry"
    );

    // The EDGE is a layout position, so it is pinned by ORDER inside Modal's
    // header row: chevron before the title, X after it. `full-screen` is the
    // only thing that selects between them, and the two are mutually exclusive
    // `if`s so no screen can ever show both.
    // A tab's root screen (`root-screen`) drops the chevron — it was not
    // pushed, so there is nothing to pop — and a confirm dialog with its own
    // Cancel drops the X (`show-close`). Neither ever swaps one for the other.
    let modal = include_str!("../../../ui/components/modal.slint");
    let leading = modal
        .find("if root.full-screen && !root.root-screen: DismissButton")
        .expect(
            "Modal must place a back chevron on the LEADING edge when full-screen, \
             except on a tab's root screen",
        );
    let title = modal
        .find("text: root.title;")
        .expect("Modal must render a title");
    let trailing = modal
        .find("if !root.full-screen && root.show-close: DismissButton")
        .expect("Modal must place an X on the TRAILING edge when not full-screen");
    assert!(
        leading < title && title < trailing,
        "Modal's dismissal edges are reversed: the chevron must precede the \
         title and the X must follow it"
    );
    for glyph in ["Icons.x", "Icons.chevron-left"] {
        assert!(
            !modal.contains(glyph),
            "Modal must not name a dismissal glyph ({glyph}) — DismissButton owns that"
        );
    }
}

// FX6 (owner, 2026-09-26): "buttons in headers must be aligned on axis and be
// of same size. This must be applied to all places." Every icon control in a
// title row — back, close, ⋮, search, call, video, +, Shield, fullscreen — is
// `ui/components/header_button.slint` (DismissButton is one), so one box, one
// glyph, one hover and no stroke. Screens had grown their own: chat_header's
// `IconButton`, selection_bar's `BarButton`, a 24px "+" and Shield in the chat
// list, a 32px fullscreen toggle on calls, 40px "×" text glyphs in the media
// viewers, 32px emoji buttons in the file previews.

/// Every `.slint` file under ui/, as (path relative to ui/, source).
fn all_slint_sources() -> Vec<(String, String)> {
    fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {dir:?}: {e}")) {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                walk(&path, base, out);
            } else if path.extension().is_some_and(|x| x == "slint") {
                let rel = path
                    .strip_prefix(base)
                    .expect("under ui/")
                    .to_string_lossy()
                    .into_owned();
                out.push((
                    rel,
                    std::fs::read_to_string(&path).expect("read slint source"),
                ));
            }
        }
    }
    let ui = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
    let mut out = Vec::new();
    walk(&ui, &ui, &mut out);
    out.sort();
    out
}

/// The element block (`{ … }`) that is `levels` braces out from `pos`.
fn block_around(src: &str, pos: usize, levels: usize) -> &str {
    let bytes = src.as_bytes();
    let mut open = pos;
    for _ in 0..levels {
        let mut depth = 0usize;
        loop {
            if open == 0 {
                return src;
            }
            open -= 1;
            match bytes[open] {
                b'}' => depth += 1,
                b'{' if depth > 0 => depth -= 1,
                b'{' => break,
                _ => {}
            }
        }
    }
    let mut depth = 0usize;
    for (i, b) in bytes.iter().enumerate().skip(open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=i];
                }
            }
            _ => {}
        }
    }
    &src[open..]
}

#[test]
fn headers_use_the_shared_header_button() {
    let sources = all_slint_sources();
    let mut findings = Vec::new();

    // 1. No screen keeps a private header-button component.
    for (name, src) in &sources {
        for local in ["component IconButton", "component BarButton"] {
            if src.contains(local) {
                findings.push(format!("{name} defines `{local}` — use HeaderButton"));
            }
        }
    }

    // 2. A back / close / ⋮ / fullscreen glyph drawn next to its own TouchArea
    //    is a hand-rolled header button. The allowlist is the uses that are
    //    NOT in a title row, each with where it lives.
    const HEADER_GLYPHS: [&str; 8] = [
        "Icons.chevron-left",
        "Icons.x",
        "Icons.more-vertical",
        "Icons.maximize",
        "Icons.minimize",
        "\\u{00D7}",
        "\\u{2715}",
        "\\u{22EE}",
    ];
    const NOT_A_HEADER: [(&str, &str); 14] = [
        ("chat/composer_reply_preview.slint", "Icons.x"), // cancel the reply strip
        ("chat/chat_layout.slint", "Icons.x"),            // clear the picker drawer's search field
        ("chat/composer_edit_bar.slint", "Icons.x"),      // cancel the edit strip
        ("chat/pinned_bar.slint", "Icons.x"),             // dismiss the pinned banner
        ("components/connection_banner.slint", "Icons.x"), // dismiss the banner
        ("components/toast.slint", "Icons.x"),            // dismiss a toast
        ("components/emoji_picker.slint", "Icons.x"),     // clear the search field
        ("components/gif_picker.slint", "Icons.x"),       // clear the search field
        // The rows below moved files in the 2026-10-18 splits (853d5fde,
        // 85f04336, 852e5c15); the controls are the same.
        ("modals/channel_members.slint", "Icons.more-vertical"), // a member row's menu
        ("modals/friends_friends_tab.slint", "Icons.more-vertical"), // a friend row's menu
        ("sidebar/sidebar_footer.slint", "Icons.chevron-left"),  // the rail's collapse control
        ("sidebar/sidebar.slint", "Icons.chevron-left"),         // the archive list's back row
        ("chat/message_attachments.slint", "Icons.x"),           // cancel an upload on its bubble
        ("pages/register.slint", "Icons.chevron-left"),          // the avatar carousel's previous
    ];
    for (name, src) in &sources {
        if name.ends_with("header_button.slint") || name.ends_with("dismiss_button.slint") {
            continue;
        }
        for line_start in src
            .match_indices("source:")
            .chain(src.match_indices("text:"))
            .map(|(at, _)| at)
        {
            let line = &src[line_start
                ..src[line_start..]
                    .find(['\n', ';'])
                    .map_or(src.len(), |n| line_start + n)];
            for glyph in HEADER_GLYPHS {
                // `Icons.x` must not match a longer icon name.
                let hit = line.match_indices(glyph).any(|(at, _)| {
                    !line[at + glyph.len()..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '-')
                });
                if !hit || NOT_A_HEADER.contains(&(name.as_str(), glyph)) {
                    continue;
                }
                // The glyph's element is one brace out; its button two.
                if block_around(src, line_start, 2).contains("TouchArea") {
                    findings.push(format!(
                        "{name} hand-rolls a header button around {glyph} — use HeaderButton \
                         (or DismissButton for back/close) from ui/components/"
                    ));
                }
            }
        }
    }

    // 3. Every title row with an icon control goes through the shared one.
    for header in [
        "components/modal.slint",
        "chat/chat_header.slint",
        "chat/selection_bar.slint",
        "chat/thread_panel.slint",
        // The sidebar's title row moved to sidebar_header.slint (852e5c15).
        "sidebar/sidebar_header.slint",
        "calls/device_picker.slint",
        "calls/active_call_view.slint",
        "modals/user_profile.slint",
        "modals/jarvis_memory.slint",
        "settings/settings_screen.slint",
        "components/code_preview_panel.slint",
        "components/pdf_preview_panel.slint",
        "components/image_viewer.slint",
        "components/video_player.slint",
        "pages/register.slint",
        // app.slint's one titled overlay became keyboard_shortcuts.slint (7ab433cf).
        "modals/keyboard_shortcuts.slint",
    ] {
        let src = &sources
            .iter()
            .find(|(n, _)| n == header)
            .unwrap_or_else(|| panic!("ui/{header} is gone — update this list"))
            .1;
        if !src.contains("HeaderButton {") && !src.contains("DismissButton {") {
            findings.push(format!(
                "ui/{header} has a header with no HeaderButton in it"
            ));
        }
    }

    // 4. The shared control owns geometry; GlassSurface owns its optical edge.
    let button = include_str!("../../../ui/components/header_button.slint");
    for token in [
        "Spacing.header-action-box-touch",
        "Spacing.header-action-box",
        "Spacing.header-glyph-touch",
        "Spacing.header-glyph",
        "accessible-label: root.label;",
    ] {
        if !button.contains(token) {
            findings.push(format!("HeaderButton lost `{token}`"));
        }
    }
    // The only stroke allowed is the keyboard focus ring (9c4e86e9): every
    // border is conditioned on key focus and drawn in Colors.focus-ring.
    if button
        .lines()
        .filter(|l| l.contains("border-width:"))
        .any(|l| !l.contains("keys.has-focus ?"))
        || button.matches("border-color:").count()
            != button.matches("border-color: Colors.focus-ring;").count()
    {
        findings
            .push("HeaderButton draws its own stroke instead of using the shared material".into());
    }
    // 5. It centres itself on the row's axis (RC24 D1). A fixed root height
    // leaves the button at the TOP of any taller HorizontalLayout; the root
    // must stretch to the row (floor: the box) and centre the box inside.
    let root_body = &button[button.find("export component HeaderButton").unwrap()..];
    let root_body = &root_body[..root_body
        .find("box := GlassSurface")
        .expect("HeaderButton lost its inner box")];
    if root_body.lines().any(|l| l.starts_with("    height:")) {
        findings.push(
            "HeaderButton's root fixes its height — it will ride the top of a taller row".into(),
        );
    }
    if !root_body.contains("min-height: self.width;") {
        findings.push("HeaderButton's root lost `min-height: self.width;`".into());
    }
    if !button.contains("y: (parent.height - self.height) / 2;") {
        findings.push("HeaderButton no longer centres its box vertically".into());
    }

    assert!(
        findings.is_empty(),
        "header buttons drifted:\n  {}",
        findings.join("\n  ")
    );
}

/// H3 (User Control and Freedom): every irreversible action in the app sat one
/// click from done, in the same row rhythm as reversible ones ("Archive",
/// "Unmute"). Each now takes the two-step reveal Settings already used for
/// Delete Account — ONE destructive vocabulary, not one per screen.
///
/// Leave Channel is gated unconditionally rather than only for private
/// channels: a control that is sometimes destructive and sometimes not, with
/// no visual difference, is worse than one that always asks.
///
/// FAILS BEFORE: all three fired their callback straight from the button's
/// `clicked`, and none of the three `show-*-confirm` properties existed.
#[test]
fn destructive_actions_need_a_second_click() {
    // (screen, where the flag is declared, where the buttons live, confirm
    // flag, the callback it gates). Channel settings' danger zone is its own
    // component, ChannelDangerSection, bound two-way to the modal's flags.
    let settings = include_str!("../../../ui/modals/channel_settings.slint");
    let danger = include_str!("../../../ui/modals/channel_danger.slint");
    let history = include_str!("../../../ui/calls/call_history_screen.slint");
    let screens: [(&str, &str, &str, &str, &str); 3] = [
        (
            "channel_settings/delete",
            settings,
            danger,
            "show-delete-confirm",
            "root.delete-channel();",
        ),
        (
            "channel_settings/leave",
            settings,
            danger,
            "show-leave-confirm",
            "root.leave-channel();",
        ),
        (
            "call_history/clear",
            history,
            history,
            "show-clear-confirm",
            "root.clear-history();",
        ),
    ];
    for flag in ["show-delete-confirm", "show-leave-confirm"] {
        assert!(
            settings.contains(&format!("{flag} <=> root.{flag};"))
                && danger.contains(&format!("in-out property <bool> {flag};")),
            "the danger section must share the modal's {flag}"
        );
    }

    for (name, decl, src, flag, callback) in screens {
        assert!(
            decl.contains(&format!("property <bool> {flag}: false;")),
            "{name}: must gate the destructive action behind an explicit confirm reveal"
        );
        // The FIRST button may only reveal the confirm — never fire. Where the
        // reveal lives is the screen's business (call history's is in a header
        // ⋮ menu at the end of the file), so this is not a source-order check:
        // every place the action fires must sit inside a conditional that
        // tests the flag, and the reveal must not be inside one.
        let reveal = src
            .find(&format!("root.{flag} = true;"))
            .unwrap_or_else(|| panic!("{name}: the button must reveal the confirm step"));
        assert!(
            !gated_on(&enclosing_if(src, reveal), flag),
            "{name}: the reveal is itself behind the confirm — nothing can open it"
        );
        let fires: Vec<usize> = src.match_indices(callback).map(|(at, _)| at).collect();
        assert!(
            !fires.is_empty(),
            "{name}: the confirm step must still be able to act"
        );
        for fire in fires {
            assert!(
                gated_on(&enclosing_if(src, fire), flag),
                "{name}: {callback} is reachable without the confirm reveal — the gate is bypassed"
            );
        }
        // Reopening must not land on the confirm step (possibly for a
        // different channel), so the reveal resets whenever the screen is
        // shown or hidden.
        let reset = decl
            .find("changed show-modal =>")
            .unwrap_or_else(|| panic!("{name}: no reset-on-open handler"));
        assert!(
            decl[reset..reset + 200].contains(&format!("self.{flag} = false;")),
            "{name}: {flag} must reset on open, or a screen closed mid-confirm \
             reopens already asking to do the irreversible thing"
        );
    }
}

/// The conditions of every `if …:` element enclosing `pos`, innermost first,
/// joined with ` && ` — the text between `if` and the end of each element
/// header, found by walking out through the unmatched `{` braces. Empty when
/// no conditional encloses it.
fn enclosing_if(src: &str, pos: usize) -> String {
    let bytes = src.as_bytes();
    let mut conds = Vec::new();
    let mut depth = 0usize;
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                let line_start = src[..i].rfind('\n').map_or(0, |n| n + 1);
                if let Some(cond) = src[line_start..i].trim().strip_prefix("if ") {
                    conds.push(cond);
                }
            }
            _ => {}
        }
    }
    conds.join(" && ")
}

/// `cond` requires `root.{flag}` to be TRUE — a `!root.{flag}` does not count.
fn gated_on(cond: &str, flag: &str) -> bool {
    let needle = format!("root.{flag}");
    cond.match_indices(&needle)
        .any(|(at, _)| at == 0 || cond.as_bytes()[at - 1] != b'!')
}

/// Touch-target minimums are an accessibility floor, not a style preference.
/// The profile's shared-content pill was a 40px shell with a 3px inset, so the
/// chip you actually tap was 34px. The shell is now sized FROM the chip.
#[test]
fn shared_content_pill_tabs_clear_the_touch_floor() {
    // Since 6a4b8da7 the pill strip is a card of category rows, each opening
    // its own profile page. Each row is a full list row: the touch floor holds
    // because the row height is the list-row token, never a literal.
    let src = include_str!("../../../ui/modals/user_profile.slint");
    let strip = src
        .find("for category in root.shared-tabs: Rectangle {")
        .expect("profile must have a shared-content tab strip");
    assert!(
        src[strip..strip + 200].contains("height: root.row-height;"),
        "each shared-content category row must be a full list row"
    );
    assert!(
        src.contains(
            "property <length> row-height: root.mobile-mode ? Spacing.list-row-height-touch"
        ),
        "on touch the rows must use the touch list-row height"
    );
    let spacing = include_str!("../../../ui/theme/spacing.slint");
    assert!(
        spacing.contains("out property <length> touch-target-min: 48px;")
            && spacing.contains(
                "out property <length> list-row-height-touch: 56px * Appearance.text-grow;"
            ),
        "the touch list row must clear the 48px touch floor"
    );
}

// ============================================================================
// DROPPED-P1s — findings that a completeness review found were never assigned
// to any work package. See docs/OPEN-ITEMS.md §58, §59, §63.
// ============================================================================

/// FEAT-8: the empty-state "Browse channels" CTA — the first control a
/// brand-new account ever sees — was dead.
///
/// `ChannelList` (now `ChatList`, `ui/sidebar/chat_list.slint`) emitted
/// `join-channel-clicked` from its empty-state CTA, and the empty state rendered exactly when
/// `channels.length == 0`. Its ONLY instantiation, in
/// `ui/sidebar/sidebar.slint`, bound `channel-selected` and
/// `channel-context-menu-requested` and not this one, and no Rust `on_*`
/// existed either — so the button did nothing at all.
///
/// This pins the whole chain: emitter -> ChatList instantiation -> sidebar
/// root callback -> app.slint, which opens the join tab of CreateChannelModal.
#[test]
fn sidebar_empty_state_join_cta_is_wired_end_to_end() {
    let sidebar_src = include_str!("../../../ui/sidebar/sidebar.slint");
    let app_src = include_str!("../../../ui/app_sidebar_host.slint");

    // The phone keeps its Browse channels action in the flat list.
    // Expanded cards use the friend-first empty state.
    let empty = sidebar_src
        .find("if entry.kind == \"empty\"")
        .expect("the sidebar must render an empty state");
    let cta = sidebar_src[empty..]
        .find("text: @tr(\"Browse channels\");")
        .expect("the empty state must still offer Browse channels")
        + empty;
    let tail = &sidebar_src[cta..cta + 700];
    assert!(
        tail.contains("accessible-action-default => { root.join-channel-clicked(); }")
            && tail.contains("clicked => { root.join-channel-clicked(); }"),
        "the empty state's Browse channels must emit join-channel-clicked"
    );

    // The sidebar re-emits it, and AppSidebarHost opens the join modal.
    assert!(
        sidebar_src.contains("callback join-channel-clicked();"),
        "Sidebar must declare the callback it forwards to"
    );
    let handler = app_src
        .find("join-channel-clicked =>")
        .expect("AppSidebarHost must handle the sidebar's join-channel-clicked");
    let tail = &app_src[handler..handler + 220];
    assert!(
        tail.contains(r#"ModalHostState.create-channel-initial-tab = 1"#)
            && tail.contains(r#"ModalHostState.nav-push("create-channel")"#),
        "join-channel-clicked must open the JOIN tab of CreateChannelModal"
    );
}

/// STUB-1a: the Tor status dot must not render "Off" as amber "connecting".
///
/// `TorStatus.state == 0` means Off — not on onion, traffic going direct
/// (`ui/anon_mode/anon_mode_global.slint`;
/// `chatter-core/src/client/mod.rs` sets it). The dot's ternary fell through to
/// `Colors.warning` for every state that was not 2 or 3, and the file's own
/// comment defined amber as "connecting" — so a build with no Tor in it showed
/// a reassuring amber dot forever, and
/// `ui/components/connection_banner.slint` only banners states 1 and 3, so
/// nothing else told the user.
#[test]
fn tor_status_dot_does_not_report_off_as_connecting() {
    let src = include_str!("../../../ui/sidebar/sidebar_footer.slint");

    // The shared Shield toggle and the legacy touch rail each carry a dot.
    let dots: Vec<_> = src
        .match_indices("TorStatus.state == 2 ? Colors.success")
        .collect();
    assert_eq!(
        dots.len(),
        2,
        "expected the Tor dot on the shared Shield toggle and the touch rail; found {}",
        dots.len()
    );

    for (at, _) in dots {
        let ternary = &src[at..at + 260];
        assert!(
            ternary.contains("TorStatus.state == 1 ? Colors.warning"),
            "amber must be reserved for state 1 (Connecting); this dot still \
             uses it as the fallback, which renders state 0 (Off — traffic is \
             going direct) as 'connecting' (STUB-1)"
        );
        // The fallback arm must not be warning.
        let fallback = ternary.split(": ").last().unwrap_or("");
        assert!(
            !fallback.starts_with("Colors.warning"),
            "the fallback arm of the Tor dot must not be amber"
        );
    }
}

/// Shield is offered in every build; only the Tor promise is gated.
///
/// STUB-1b once hid every Shield control in a build without the `onion`
/// feature, so the Android build (no onion) had no Shield entry point at all
/// (RC20). Shield is the anonymous-mailbox mode and works without Tor: core
/// sets TorStatus Unavailable and ShieldNetworkBanner says the network
/// location is not hidden. What must stay gated is the Tor status dot, which
/// without Tor would be a permanent red.
#[test]
fn shield_toggle_is_offered_without_tor_but_the_tor_dot_is_not() {
    let global_src = include_str!("../../../ui/anon_mode/anon_mode_global.slint");
    assert!(
        global_src.contains("in-out property <bool> onion-built"),
        "AnonMode must carry the mirrored `onion` Cargo feature flag"
    );

    let sidebar_src = concat!(
        include_str!("../../../ui/sidebar/sidebar.slint"),
        include_str!("../../../ui/sidebar/sidebar_header.slint"),
        include_str!("../../../ui/sidebar/sidebar_footer.slint"),
    );
    let settings_src = include_str!("../../../ui/settings/settings_screen.slint");
    assert!(
        !sidebar_src.contains("if AnonMode.onion-built:")
            && !settings_src.contains("if AnonMode.onion-built:"),
        "a Shield entry point is gated on the `onion` feature again — the \
         Android build has no onion, so it would have no Shield toggle"
    );
    let header = include_str!("../../../ui/sidebar/sidebar_header.slint");
    let footer = include_str!("../../../ui/sidebar/sidebar_footer.slint");
    let sidebar = include_str!("../../../ui/sidebar/sidebar.slint");
    assert!(!header.contains("anon-mode-clicked"));
    assert!(footer.contains("if AnonMode.shield-available: SidebarShieldToggle {"));
    assert!(sidebar.contains("if root.mobile-mode && !root.collapsed"));
    assert!(sidebar.contains("AnonMode.shield-available: SidebarShieldToggle {"));
    // The footer toggle shares its dot with the compact phone shortcut.
    assert_eq!(
        footer
            .matches(" clicked => { root.anon-mode-clicked(); }")
            .count(),
        2
    );
    assert_eq!(
        footer
            .matches("visible: AnonMode.enabled && AnonMode.onion-built;")
            .count(),
        2,
        "both Tor dot definitions must be gated on onion-built"
    );

    // Rust mirrors the Cargo feature, exactly as it does for jarvis, and the
    // real startup path runs that mirror.
    let lib_src = include_str!("../src/lib.rs");
    assert!(
        lib_src.contains(r#"set_onion_built(cfg!(feature = "onion"))"#),
        "lib.rs must mirror the `onion` Cargo feature into AnonMode.onion-built"
    );
    assert!(
        lib_src.contains("mirror_anon_mode_build(&window);"),
        "app_init must run the AnonMode build mirror on the real window"
    );

    // Dynamic: drive the real mirror (a bare `boot()` only reads back the
    // Slint default, false, which matches only a build without `onion`) and
    // check the global reflects this test binary's feature set — with and
    // without `onion`.
    use slint::ComponentHandle;
    let w = boot();
    chatter_ui::mirror_anon_mode_build(&w);
    assert!(
        !w.global::<AnonMode>().get_enabled(),
        "Shield must start off"
    );
    assert_eq!(
        w.global::<AnonMode>().get_onion_built(),
        cfg!(feature = "onion"),
        "AnonMode.onion-built must equal the compiled-in `onion` feature"
    );
}

/// FEAT-5: the "AI assistant" channel template always produced an empty
/// channel, and said nothing.
///
/// `integration_client.rs` hardcodes `secrets: Default::default()`, the server
/// requires `secrets["api_key"]` unconditionally
/// (`internal/services/ai/providers/factory.go:85`) and validates BEFORE it
/// writes (`integration/service/service.go:89` runs `handler.Initialize` ahead
/// of `CreateIntegration` at `:96`), so the integration was never created — and
/// the client swallowed the error with a `tracing::error!`.
///
/// The honest resolution is removal: the template is gated on the
/// off-by-default `ai-channel-template` Cargo feature, mirrored into
/// `AiIntegrationGlobal.channel-template-enabled`, so it is not rendered at
/// all in a default build. The error is surfaced rather than logged for the
/// build that turns it on.
#[test]
fn ai_assistant_channel_template_is_off_and_its_failure_is_surfaced() {
    let global_src = include_str!("../../../ui/ai/ai_global.slint");
    assert!(
        global_src.contains("in-out property <bool> channel-template-enabled: false"),
        "the AI-assistant template flag must default to false"
    );

    // The whole template block is behind the gate.
    let modal_src = include_str!("../../../ui/modals/create_channel.slint");
    assert!(
        modal_src.contains("if AiIntegrationGlobal.channel-template-enabled: VerticalLayout {"),
        "the AI-assistant block in create_channel.slint must be gated on \
         AiIntegrationGlobal.channel-template-enabled (FEAT-5)"
    );

    // Rust mirrors the Cargo feature.
    let lib_src = include_str!("../src/lib.rs");
    assert!(
        lib_src.contains(r#"set_channel_template_enabled(cfg!(feature = "ai-channel-template"))"#),
        "lib.rs must mirror the `ai-channel-template` Cargo feature"
    );

    // The failure is reported, not swallowed. The old code's whole response to
    // a failed integration was a tracing::error!.
    let handler_src = include_str!("../src/bin_ui/features/modals/create_channel.rs");
    let at = handler_src
        .find("Failed to create AI integration")
        .expect("the AI integration failure path must still exist");
    let tail = &handler_src[at..];
    assert!(
        tail.contains("set_toast_message") && tail.contains(r#"set_toast_variant("error""#),
        "a failed AI integration must surface an error toast, not only a log \
         line — the channel is created either way and the user was told nothing"
    );
    assert!(
        tail.contains("the AI assistant was not added"),
        "the toast must say what actually happened"
    );

    // Dynamic: default build renders no AI template.
    use slint::ComponentHandle;
    let w = boot();
    assert_eq!(
        w.global::<AiIntegrationGlobal>()
            .get_channel_template_enabled(),
        cfg!(feature = "ai-channel-template"),
        "AiIntegrationGlobal.channel-template-enabled must equal the compiled-in feature"
    );
    assert!(
        !cfg!(feature = "ai-channel-template"),
        "the ai-channel-template feature must stay OFF in the default test build: \
         nothing on that path can supply the provider API key the server requires"
    );
}

/// §124 1b: the Calls screen was reachable only from the phone tab bar, so a
/// two-pane tablet (touch, >= 600 dp) had no way in. The tablet uses the
/// sidebar footer and the phone uses its Calls tab.
#[test]
fn tablet_sidebar_opens_the_calls_screen() {
    use slint::ComponentHandle;
    require_element_queries();
    no_keyring();
    enter_test_rt();
    let tmp = tempfile::tempdir().unwrap();
    headless_dir(tmp.path());
    let w = boot();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    chatter_ui::bin_ui::features::sidebar::wire(&w, &client);
    w.set_current_view("main".into());
    w.set_is_mobile_platform(true);

    // Two-pane tablet.
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));
    assert!(
        !w.get_compact_layout(),
        "1000 dp must be the two-pane layout"
    );
    let calls = testing::ElementHandle::find_by_accessible_label(&w, "Calls")
        .find(|element| element.accessible_role() == Some(testing::AccessibleRole::Button))
        .expect("no Calls button in the tablet sidebar footer");
    calls.invoke_accessible_default_action();
    assert_eq!(
        w.global::<chatter_ui::SidebarPane>()
            .get_active_tab()
            .as_str(),
        "calls",
        "the sidebar Calls button did not raise the Calls screen"
    );

    // Missed calls surface on the footer button.
    w.global::<chatter_ui::SidebarPane>()
        .set_active_tab("chats".into());
    w.global::<chatter_ui::CallView>().set_missed_call_count(3);
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Calls, 3 missed")
            .next()
            .is_some(),
        "missed-call count is not on the sidebar Calls button"
    );

    // Phone: the tab bar owns the entry; the sidebar must not duplicate it.
    w.global::<chatter_ui::CallView>().set_missed_call_count(0);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    assert!(w.get_compact_layout());
    // The tab bar's own Calls tab carries the same label (an accessible tab
    // since ae492dbb, over its visible Text), so exactly one control.
    assert_eq!(
        testing::ElementHandle::find_by_accessible_label(&w, "Calls")
            .filter(|e| e.accessible_role() != Some(testing::AccessibleRole::Text))
            .count(),
        1,
        "phone layout shows a sidebar Calls row next to the tab bar's Calls tab"
    );
}

// §124 1b: channel member rows showed initials even for a member with an
// avatar — `ChannelMemberData` had no image field at all. The row converter
// must carry the member's decoded avatar into the settings member list, and
// leave it empty (initials fallback) when there is none.
#[test]
fn channel_member_row_carries_avatar() {
    use chatter_core::domain::channel::{MemberRole, MemberWithProfile, Membership};
    use chatter_ui::bin_ui::converters::member_to_slint;
    use slint::{Model, ModelRc, VecModel};
    let w = boot();

    let member = |avatar: Option<Vec<u8>>| MemberWithProfile {
        membership: Membership {
            channel_id: uuid::Uuid::new_v4().into(),
            user_id: uuid::Uuid::new_v4().into(),
            role: MemberRole::Member,
            joined_at: chrono::Utc::now(),
            last_read_message_id: None,
            is_muted: false,
            muted_until: None,
            notification_preference: Default::default(),
        },
        display_name: "P2".into(),
        username: String::new(),
        avatar_bytes: avatar,
        moderation: Default::default(),
        unverified: false,
    };

    let with = member_to_slint(&member(Some(TINY_PNG.to_vec())));
    let without = member_to_slint(&member(None));
    assert_eq!(
        without.avatar_source.size().width,
        0,
        "no avatar must fall back to initials"
    );

    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_members(ModelRc::new(VecModel::from(vec![with, without])));
    let rows = w
        .global::<chatter_ui::ModalHostState>()
        .get_channel_settings_members();
    let bound = rows.row_data(0).expect("row 0").avatar_source;
    assert!(
        bound.size().width > 0,
        "member avatar did not reach the channel-settings member row"
    );
}

/// Tap the visible Text labelled `label` at its centre, as a finger would.
/// Text takes no input, so the tap lands on whatever TouchArea is under it.
fn tap_text(w: &MainWindow, label: &str) {
    let text = testing::ElementHandle::find_by_accessible_label(w, label)
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Text))
        .unwrap_or_else(|| panic!("no Text labelled {label:?} on screen"));
    text.mock_single_click(slint::platform::PointerEventButton::Left);
}

fn tap_switch(w: &MainWindow, label: &str) {
    let switch = testing::ElementHandle::find_by_accessible_label(w, label)
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Switch))
        .unwrap_or_else(|| panic!("no switch labelled {label:?} on screen"));
    switch.mock_single_click(slint::platform::PointerEventButton::Left);
}

/// §124: the Mute and AI toggles in Channel Settings (and the app-settings
/// toggle rows, which share `ToggleRow`) responded only to the 44x24 switch.
/// Tapping the row's label must flip the state, tapping the switch must flip
/// it exactly once (not once for the switch and again for the row under it),
/// and a state pushed from Rust after a tap must still reach the switch — a
/// one-way `checked:` binding would have been dropped by the first tap.
#[test]
fn toggle_rows_flip_from_anywhere_on_the_row() {
    use slint::ComponentHandle;
    require_element_queries();
    let w = boot();
    w.set_current_view("main".into());
    settle_view_handoff();
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));

    // Boot has no startup feature wiring. Enable the optional AI row under test.
    w.global::<chatter_ui::JarvisGlobal>().set_enabled(true);

    // ---- Channel Settings > Notifications: Mute + AI ------------------------
    let muted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<bool>::new()));
    let m = muted.clone();
    w.global::<chatter_ui::ModalHostState>()
        .on_channel_settings_toggle_mute(move |v| m.borrow_mut().push(v));
    let ai = std::rc::Rc::new(std::cell::RefCell::new(Vec::<bool>::new()));
    let a = ai.clone();
    w.global::<chatter_ui::ModalHostState>()
        .on_channel_settings_toggle_ai(move |v| a.borrow_mut().push(v));

    chatter_ui::bin_ui::features::back::push(&w, "channel-settings");
    slint::platform::update_timers_and_animations();
    // Let the sheet's entrance animation settle so taps land on its rows.
    testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
    slint::platform::update_timers_and_animations();
    tap_text(&w, "Notifications");

    tap_text(&w, "Mute channel");
    assert!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_muted(),
        "tapping the Mute label did not mute"
    );
    assert_eq!(
        *muted.borrow(),
        vec![true],
        "the Mute row tap did not reach the handler once"
    );

    tap_switch(&w, "Mute channel");
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_muted(),
        "tapping the Mute switch did not unmute"
    );
    assert_eq!(
        *muted.borrow(),
        vec![true, false],
        "one tap on the switch fired more than one toggle (switch + row underneath)"
    );

    // Core snapping the value back (as the AI handler does on a failed save)
    // must still reach the switch after the user has tapped it.
    tap_text(&w, "AI assistant");
    assert!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_ai_enabled(),
        "tapping the AI label did not enable it"
    );
    assert_eq!(*ai.borrow(), vec![true]);
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_ai_enabled(false);
    let ai_switch = testing::ElementHandle::find_by_accessible_label(&w, "AI assistant")
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Switch))
        .expect("AI switch");
    assert_eq!(
        ai_switch.accessible_checked(),
        Some(false),
        "a value set from Rust after a tap no longer reaches the switch"
    );

    // ---- App settings > Privacy: a ToggleRow outside the modal --------------
    chatter_ui::bin_ui::features::back::close(&w, "channel-settings");
    // The App lock card (78fd3d41) sits above Read receipts in Privacy and
    // pushed the row below an 800px window, where it is not instantiated
    // until scrolled to. A taller window keeps the row on screen.
    w.window().set_size(slint::LogicalSize::new(1000.0, 1600.0));
    chatter_ui::bin_ui::features::back::push(&w, "settings");
    slint::platform::update_timers_and_animations();
    testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
    slint::platform::update_timers_and_animations();
    // Settings' section list rows are accessible tabs since 77816701 (their
    // label Text is no longer a separate node): tap the row itself.
    testing::ElementHandle::find_by_accessible_label(&w, "Privacy")
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Tab))
        .expect("no Privacy section tab on screen")
        .mock_single_click(slint::platform::PointerEventButton::Left);
    settle_view_handoff();
    let settings = w.global::<chatter_ui::SettingsPane>();
    assert_eq!(settings.get_navigation_section().as_str(), "privacy");
    let changes = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let events = changes.clone();
    settings.on_settings_read_receipts_changed(move |value| events.borrow_mut().push(value));
    let before = settings.get_settings_read_receipts();
    // The title names the switch. Tap the visible detail beneath it to
    // exercise the row's TouchArea independently of the switch.
    tap_text(&w, "Let others know when you've read their messages");
    assert_eq!(settings.get_settings_read_receipts(), !before);
    assert_eq!(*changes.borrow(), vec![!before]);
    tap_switch(&w, "Read receipts");
    assert_eq!(settings.get_settings_read_receipts(), before);
    assert_eq!(*changes.borrow(), vec![!before, before]);
}

/// Disappearing messages: the picker's choices come from core in Signal's
/// order, and the DM-settings row is offered for a friend only — core announces
/// the timer over the friend DM and has no DM to announce it on otherwise.
#[test]
fn disappearing_picker_offers_presets_to_friends_only() {
    use chatter_ui::DisappearingGlobal;
    use slint::{ComponentHandle, Model};
    let (rt, _tmp, client, w) = wired_offline();
    let _guard = rt.enter();
    chatter_ui::bin_ui::features::chat::disappearing::wire(&w, &client);

    let g = w.global::<DisappearingGlobal>();
    let labels: Vec<String> = g
        .get_options()
        .iter()
        .map(|o| o.label.to_string())
        .collect();
    assert_eq!(
        labels,
        [
            "Off",
            "30 seconds",
            "5 minutes",
            "1 hour",
            "8 hours",
            "1 day",
            "1 week",
            "4 weeks"
        ]
    );
    let seconds: Vec<i32> = g.get_options().iter().map(|o| o.seconds).collect();
    assert_eq!(
        seconds,
        [0, 30, 300, 3_600, 28_800, 86_400, 604_800, 2_419_200]
    );

    // No conversation open: no timer beside the header's name.
    assert_eq!(g.get_header_label().as_str(), "");

    let peer = chatter_core::domain::ids::UserId::new();
    chatter_ui::bin_ui::features::chat::disappearing::show_for_profile(&w, &client, &peer, false);
    assert!(
        !g.get_dm_can_set(),
        "a non-friend has no DM to carry a timer"
    );

    // Since 1fd9f6ab the friend's state is read off the UI thread and lands
    // through `upgrade_in_event_loop`, which this no-event-loop harness never
    // runs. So pin the gate's two halves instead: the UI asks core only for a
    // friend, and core lets either side of a friend DM set the timer.
    let ui = include_str!("../src/bin_ui/features/chat/disappearing.rs");
    assert!(
        ui.contains("let can_set = is_friend && ctx.can_set_disappearing_timer(dm.clone());")
            && ui.contains("g.set_dm_can_set(can_set);"),
        "a friend's DM settings offer the picker"
    );
    let dm = chatter_core::state::ActiveConversation::ServerDm { peer_id: peer };
    assert!(
        client.can_set_disappearing_timer(dm),
        "a friend's DM settings offer the picker"
    );
    assert!(
        !client.can_set_disappearing_timer(chatter_core::state::ActiveConversation::Channel(
            chatter_core::domain::ids::ChannelId::new()
        )),
        "a channel's timer is fixed at creation"
    );
}

// ============================================================================
// F29: channel moderation (ban / unban / mute / unmute) reaches core.
//
//  L1 (DYNAMIC): the members-pane callbacks run their real handlers offline
//      without panicking (the RPCs fail with no server; the wire is what runs).
//  L2 (STATIC): each action calls its ChatterClient method, and the Slint rows
//      gate Ban/Mute on core's per-member permission, not on a UI-side rule.
// ============================================================================
#[test]
fn channel_settings_moderation_reaches_core() {
    no_keyring();
    let rt = test_rt();
    let _guard = rt.enter();
    let _tmp = tempfile::tempdir().unwrap();
    testing::init_no_event_loop();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(_tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    let w = MainWindow::new().expect("MainWindow::new");
    chatter_ui::bin_ui::features::modals::wire_channel_settings(&w, &client);
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_id(uuid::Uuid::new_v4().to_string().into());
    let target: slint::SharedString = uuid::Uuid::new_v4().to_string().into();
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_ban_member(target.clone());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_unban_member(target.clone());
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_set_member_muted(target.clone(), true, 0);
    w.global::<chatter_ui::ModalHostState>()
        .invoke_channel_settings_set_member_muted(target, false, 0);

    let src = concat!(
        include_str!("../src/bin_ui/features/modals/channel_settings/mod.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/actions.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/invites.rs"),
        include_str!("../src/bin_ui/features/modals/channel_settings/moderation.rs"),
    );
    for call in [
        ".ban_user(",
        ".unban_user(",
        ".mute_user(",
        ".unmute_user(",
        // The ban list is read through core's roster since 306bd1d8.
        ".channel_member_lists(",
    ] {
        assert!(
            src.contains(call),
            "channel settings must call ChatterClient{call}"
        );
    }
    assert!(
        include_str!("../../chatter-core/src/client/channels.rs")
            .contains("self.list_banned_members(channel_id)"),
        "core's channel_member_lists must load the ban list"
    );
    let conv = include_str!("../src/bin_ui/converters/channel.rs");
    assert!(
        conv.contains("can_ban: m.moderation.can_ban")
            && conv.contains("can_mute: m.moderation.can_mute"),
        "Ban/Mute visibility must come from core's MemberModeration"
    );
    let slint = include_str!("../../../ui/modals/channel_members.slint");
    let settings = include_str!("../../../ui/modals/channel_settings.slint");
    // Per-member actions live in one member menu since 88756309; it still
    // gates on core's per-member flags.
    assert!(
        slint.contains("if root.menu-member.can-ban: MemberMenuItem {")
            && slint.contains(
                "if root.menu-member.can-mute && root.menu-member.muted: MemberMenuItem {"
            )
            && slint.contains(
                "if root.menu-member.can-mute && !root.menu-member.muted: VerticalLayout {"
            )
    );
    assert!(slint.contains("root.unban-member(row.banned.user-id)"));
    assert!(settings.contains("unban-member(arg0) => { root.unban-member(arg0); }"));
}

#[test]
fn profile_mesh_switch_controls_the_phone_dock() {
    use slint::ComponentHandle;
    require_element_queries();
    let w = boot();
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    w.global::<chatter_ui::AuthFlow>().set_is_signed_in(true);
    w.set_current_view("main".into());
    let sidebar = w.global::<chatter_ui::SidebarPane>();
    sidebar.set_active_tab("profile".into());
    settle_view_handoff();

    let mesh = w.global::<chatter_ui::MeshGlobal>();
    let visible = |role| {
        testing::ElementHandle::find_by_accessible_label(&w, "Mesh")
            .any(|e| e.accessible_role() == Some(role))
    };
    use testing::AccessibleRole::{Switch, Tab};
    assert!(!visible(Switch) && !visible(Tab));
    mesh.set_enabled(true);
    settle_view_handoff();
    assert!(visible(Switch) && !visible(Tab));

    let requests = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let recorded = requests.clone();
    mesh.on_set_mesh_on(move |value| recorded.borrow_mut().push(value));
    for expected in [true, false] {
        tap_switch(&w, "Mesh");
        settle_view_handoff();
        assert_eq!(mesh.get_mesh_on(), expected);
        assert_eq!(visible(Tab), expected);
        assert_eq!(sidebar.get_active_tab().as_str(), "profile");
    }
    assert_eq!(*requests.borrow(), [true, false]);

    // Startup and permission rollback both push the value from Rust.
    mesh.set_mesh_on(true);
    settle_view_handoff();
    assert!(visible(Tab));
    mesh.set_mesh_on(false);
    settle_view_handoff();
    assert!(visible(Switch) && !visible(Tab));
}

/// UX3 (owner decisions 2026-09-26): Settings left the tab bar for the
/// Profile tab's account menu, and the chat list's create actions moved from
/// in-list rows to a '+' (a FAB on a phone).
#[test]
fn ux3_account_menu_pushes_settings_and_fab_opens_create_menu() {
    use chatter_ui::Appearance;
    use chatter_ui::bin_ui::features::back;
    use slint::ComponentHandle;
    require_element_queries();
    let w = boot();
    back::wire(&w);
    w.set_current_view("main".into());
    settle_view_handoff();

    // The bar is Chats, Calls, Contacts, Profile; nothing routes to a
    // Settings tab any more.
    let nav = include_str!("../../../ui/components/mobile_bottom_nav.slint");
    assert!(
        !nav.contains(r#"tab-selected("settings")"#),
        "Settings is back in the tab bar"
    );
    assert_eq!(
        nav.matches("\n    NavTab {").count(),
        4,
        "the tab bar is not four tabs"
    );
    let app = include_str!("../../../ui/app.slint");
    assert!(
        !app.contains(r#"active-tab = "settings""#),
        "something still opens Settings as a tab"
    );

    // Account menu › Settings pushes Settings over the Profile tab.
    let opened = std::rc::Rc::new(std::cell::Cell::new(0));
    let o = opened.clone();
    w.global::<chatter_ui::SidebarPane>()
        .on_settings_clicked(move || o.set(o.get() + 1));
    w.global::<chatter_ui::AuthFlow>().set_is_signed_in(true);
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));
    settle_view_handoff();
    testing::ElementHandle::find_by_accessible_label(&w, "Profile")
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Button))
        .expect("sidebar Profile button")
        .mock_single_click(slint::platform::PointerEventButton::Left);
    settle_view_handoff();
    // Exclude the sidebar gear, which has the same accessible name.
    let settings_row = testing::ElementHandle::find_by_element_type_name(&w, "AccountMenu")
        .next()
        .expect("Profile did not open the account menu")
        .query_descendants()
        .match_predicate(|e| {
            e.accessible_role() == Some(testing::AccessibleRole::Button)
                && e.accessible_label().as_deref() == Some("Settings")
        })
        .find_first()
        .expect("the account menu has no Settings row");
    settings_row.mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(
        w.get_active_modal().as_str(),
        "settings",
        "the Settings row did not push Settings"
    );
    assert!(w.global::<chatter_ui::ModalHostState>().get_settings_open());
    assert_eq!(
        opened.get(),
        1,
        "Settings opened without hydrating (settings-clicked)"
    );
    assert!(back::handle_back(&w));
    assert_eq!(
        (
            w.global::<chatter_ui::SidebarPane>()
                .get_active_tab()
                .as_str(),
            w.get_active_modal().as_str()
        ),
        ("profile", "none")
    );

    // Night mode shows the palette in force and pins the opposite one.
    let appearance = w.global::<Appearance>();
    appearance.set_theme("dark".into());
    settle_view_handoff();
    tap_switch(&w, "Night mode");
    assert_eq!(
        appearance.get_theme().as_str(),
        "light",
        "Night mode off did not pick Light"
    );
    tap_switch(&w, "Night mode");
    assert_eq!(
        appearance.get_theme().as_str(),
        "dark",
        "Night mode on did not pick Dark"
    );

    // Phone: the FAB is on the Chats list and opens the create menu, and is
    // gone while anything is pushed over the list.
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    settle_view_handoff();
    testing::ElementHandle::find_by_accessible_label(&w, "Chats")
        .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Tab))
        .expect("phone Chats tab")
        .mock_single_click(slint::platform::PointerEventButton::Left);
    settle_view_handoff();
    assert_eq!(
        w.global::<chatter_ui::SidebarPane>()
            .get_active_tab()
            .as_str(),
        "chats"
    );
    let fab = || {
        testing::ElementHandle::find_by_accessible_label(&w, "Create")
            .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Button))
    };
    fab()
        .expect("no create FAB on the phone Chats list")
        .mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(w.get_active_modal().as_str(), "create-menu");
    settle_view_handoff();
    assert!(fab().is_none(), "the FAB stayed up over its own menu");
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "New section")
            .next()
            .is_some(),
        "the create menu has no New Section"
    );
    assert!(back::handle_back(&w));
    assert_eq!(w.get_active_modal().as_str(), "none");
}

/// D1 / RC24 D5: a call answered from the phone's chat list raises the pane;
/// when the call ends the phone falls back to the list — whether or not a chat
/// was left behind the pane (opening a DM then Back leaves `channel-name` set,
/// which is what defeated the old `channel-name == ""` guard). A call over an
/// open chat returns to that chat. The steps below mirror `open_call_screen`
/// (calls/incoming.rs), which is private to its module.
#[test]
fn phone_call_end_without_chat_returns_to_list() {
    use slint::ComponentHandle;
    let w = boot();
    w.set_current_view("main".into());
    w.set_is_mobile_platform(true);
    w.window().set_size(slint::LogicalSize::new(400.0, 800.0));
    assert!(w.get_compact_layout());
    let tick = slint::platform::update_timers_and_animations;
    let answer = |w: &MainWindow| {
        // `changed` handlers run on the next tick, not inside the setter.
        w.global::<chatter_ui::CallView>()
            .set_active_call_visible(true);
        // As calls/incoming.rs open_call_screen: Accept saves the route the
        // call covers, and the call's end restores it (faecc37f).
        w.global::<chatter_ui::CallView>().invoke_save_call_route();
        if !w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat() {
            w.global::<chatter_ui::CallView>()
                .set_call_raised_pane(true);
        }
        w.global::<chatter_ui::SidebarPane>()
            .set_mobile_show_chat(true);
        tick();
    };

    // Answered from the list, no chat ever opened.
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("".into());
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(false);
    tick();
    answer(&w);
    w.global::<chatter_ui::CallView>()
        .set_active_call_visible(false);
    tick();
    assert!(
        !w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "call end left the phone on the empty pane"
    );

    // Opened a DM, went Back, then answered from the list.
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("Bob".into());
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    tick();
    assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
    tick();
    assert!(!w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat());
    answer(&w);
    w.global::<chatter_ui::CallView>()
        .set_active_call_visible(false);
    tick();
    assert!(
        !w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "call end opened the last DM instead of the list"
    );

    // Answered over an open chat: stays in it.
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    tick();
    answer(&w);
    w.global::<chatter_ui::CallView>()
        .set_active_call_visible(false);
    tick();
    assert!(
        w.global::<chatter_ui::SidebarPane>().get_mobile_show_chat(),
        "call end closed the chat it was placed from"
    );
}

/// Glass optics stay centralized and outside the scroll delegates fixed by PERF1/PERF2.
#[test]
fn glass_material_is_chrome_only_with_one_optical_edge() {
    let sources = all_slint_sources();
    let mut backdrops = Vec::new();
    for (name, src) in &sources {
        let code = src
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        if code.contains("Backdrop {") {
            backdrops.push(name.as_str());
        }
        if code.contains("Materials.glass-edge") {
            assert_eq!(
                name, "components/glass_surface.slint",
                "optical edges belong only to GlassSurface"
            );
        }
        if name.ends_with("_list_item.slint") || name == "chat/message_item.slint" {
            assert!(
                !code.contains("GlassSurface"),
                "{name} puts glass in a scroll delegate"
            );
            assert!(
                !code.contains("Backdrop"),
                "{name} samples the backdrop while scrolling"
            );
            assert!(
                !code.contains("drop-shadow-"),
                "{name} restores a per-row shadow"
            );
        }
    }
    assert_eq!(backdrops, ["components/glass_surface.slint"]);
    let glass = sources
        .iter()
        .find(|(name, _)| name == "components/glass_surface.slint")
        .unwrap()
        .1
        .as_str();
    assert!(glass.contains("Appearance.glass-effects"));
    let popup = include_str!("../../../ui/components/popup_surface.slint");
    assert!(popup.contains("PopupSurface inherits GlassSurface"));
    assert!(popup.contains("Appearance.glass-effects ? Materials.regular : Colors.surface-card"));
    assert!(popup.contains("popup-rim: true;"));
    assert!(glass.contains("border-width: root.popup-rim ? 1px :"));
    assert!(glass.contains("border-color: root.popup-rim ? Colors.border"));

    let menu = include_str!("../../../ui/chat/message_context_menu.slint");
    assert!(menu.contains("menu-container := PopupSurface {"));
    let picker_action = menu.split_once("picker-action := IconAction {").unwrap().1;
    assert!(
        picker_action
            .split_once("clicked =>")
            .unwrap()
            .0
            .contains("outlined: true;")
    );
    assert!(glass.contains("Appearance.reduce-motion"));
    assert!(
        !glass.contains("iteration-count"),
        "glass must settle without an idle animation loop"
    );
    let modal = sources
        .iter()
        .find(|(name, _)| name == "components/modal_container.slint")
        .unwrap()
        .1
        .as_str();
    assert!(
        modal.contains("material-enabled: root.phone-sheet;"),
        "only phone sheets use glass on the modal shell"
    );
}

#[test]
fn sidebar_search_and_create_have_separate_controls() {
    let header = include_str!("../../../ui/sidebar/sidebar_header.slint");
    // Search and Create are the sidebar cards' glass, not flat fills.
    let card_glass =
        "material-tint: Appearance.glass-effects ? Materials.regular : Colors.surface-card;";
    assert!(header.contains("spacing: Spacing.panel-gutter;"));
    let create = header.find("if !root.mobile-mode: GlassSurface {").unwrap();
    assert!(header[..create].contains("horizontal-stretch: 1;"));
    assert!(header[..create].contains(card_glass));
    assert!(header[create..].contains("width: 40px;"));
    for token in [
        card_glass,
        "show-edge: false;",
        "popup-rim: true;",
        "border-radius: parent.border-radius - 1px;",
        "background: Colors.tint-strong;",
    ] {
        assert!(header[create..].contains(token));
    }
    assert!(header[create..].contains("control-radius: Spacing.radius-panel;"));
}

/// Chrome must sample scrolling content, with clearance inside the scroll range.
#[test]
fn floating_chrome_keeps_content_insets_and_clear_materials() {
    let chat = include_str!("../../../ui/chat/chat_layout.slint");
    let list = include_str!("../../../ui/chat/message_list.slint");
    let sidebar = include_str!("../../../ui/sidebar/sidebar.slint");
    let app = include_str!("../../../ui/app.slint");
    let material = include_str!("../../../ui/theme/materials.slint");
    let nav = include_str!("../../../ui/components/mobile_bottom_nav.slint");
    assert!(
        chat.find("message-list := MessageList").unwrap()
            < chat.find("top-chrome := VerticalLayout").unwrap()
    );
    // Raised actions can outlive the keyboard. Clip above either and reserve
    // the composer inset only when the list can scroll behind the glass.
    let marker = "message-list := MessageList {";
    let viewport = squash(block_around(
        chat,
        chat.find(marker).unwrap() + marker.len(),
        1,
    ));
    assert!(viewport.contains("top-inset: top-chrome.height;"));
    assert!(viewport.contains("clip: true;"));
    assert!(viewport.contains(
        "property <bool> clip-at-composer: root.keyboard-open || composer.action-lift-height > 0px;"
    ));
    assert!(viewport.contains(concat!(
        "height: self.clip-at-composer ? max(0px, bottom-chrome.y) ",
        ": max(0px, root.height - root.drawer-occupied-height ",
        "- (root.drawer-occupied-height > 0px ? Spacing.sm : 0px));"
    )));
    assert!(viewport.contains(concat!(
        "bottom-inset: self.clip-at-composer ? 0px ",
        ": bottom-chrome.height - (root.drawer-occupied-height > 0px ? Spacing.sm : 0px);"
    )));
    assert!(chat.contains("y: root.height - self.height - root.drawer-occupied-height;"));
    assert!(list.contains("padding-top: idx == 0 ? root.top-inset + Spacing.md : Spacing.none;"));
    // The FAB clearance under the last row is the layout's tail-clearance (50ff37cf).
    assert!(list.contains("? root.bottom-inset + root.tail-clearance"));
    assert!(chat.contains("tail-clearance: Spacing.md + Spacing.touch-target-min;"));
    assert!(list.contains("(self.viewport-height - root.bottom-inset) + self.viewport-y"));
    assert!(
        list.contains("changed bottom-inset =>")
            && list.contains("root.is-at-bottom && !root.scrolling && root.jump-row < 0")
    );
    let marker = "MessageScrollPill {";
    let pill = block_around(list, list.find(marker).unwrap() + marker.len(), 1);
    assert!(pill.contains("y: root.height - root.bottom-inset - self.height - Spacing.sm;"));
    // The header floats over the list. On two-pane layouts the search
    // control and Create tile are adjacent children of the same layout.
    assert!(
        sidebar.find("central-scroll := ListView {").unwrap()
            < sidebar
                .find("if !root.collapsed && root.active-tab != \"mesh\": SidebarHeader {")
                .unwrap()
    );
    assert!(sidebar.contains("root.bottom-inset + Spacing.fab-size"));
    assert!(!app.contains("// Space held for the bottom tab bar."));
    // The contacts screen's lists are its tab components since 85f04336;
    // each pads past the floating tab bar.
    let friends = include_str!("../../../ui/modals/friends.slint");
    for (screen, lists) in [
        (
            friends,
            concat!(
                include_str!("../../../ui/modals/friends_friends_tab.slint"),
                include_str!("../../../ui/modals/friends_requests_tab.slint"),
                include_str!("../../../ui/modals/friends_blocked_tab.slint"),
            ),
        ),
        (
            include_str!("../../../ui/calls/call_history_screen.slint"),
            include_str!("../../../ui/calls/call_history_screen.slint"),
        ),
    ] {
        assert!(screen.contains("floating-content: root.mobile-mode;"));
        assert!(lists.contains(
            "padding-bottom: root.mobile-mode ? root.bottom-inset + Spacing.md : Spacing.none;"
        ));
    }
    assert_eq!(
        friends.matches("bottom-inset: root.bottom-inset;").count(),
        4
    );
    // Calls reserves space for its confirmation footer. Its actual floating
    // viewport and footer hit isolation are checked by ui_calls_menu; an
    // unconditional full-height source rule would require the native overlap.
    // The list viewports live in the tab components since 85f04336.
    assert!(
        include_str!("../../../ui/modals/friends_friends_tab.slint")
            .contains("height: root.mobile-mode ? root.height : parent.height;")
            && include_str!("../../../ui/modals/friends_requests_tab.slint")
                .contains("height: root.mobile-mode ? root.height : parent.height;")
    );
    assert!(material.contains("Appearance.glass-effects"));
    assert!(material.contains("blur-regular:") && material.contains("blur-thick:"));
    assert!(material.contains("<physical-length> glass-edge-width:"));
    assert!(
        nav.contains("background: Colors.text-primary.with-alpha(Appearance.dark ? 0.17 : 0.11);")
    );
}

/// DESIGN3: the row wrappers are just as important as the leaf delegates.
#[test]
fn repeated_chat_rows_never_sample_glass() {
    for (name, src) in all_slint_sources() {
        if name.ends_with("_list_item.slint")
            || matches!(
                name.as_str(),
                "chat/message_item.slint" | "sidebar/chat_list.slint"
            )
        {
            let code = src
                .lines()
                .map(|line| line.split("//").next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n");
            for forbidden in ["GlassSurface", "Backdrop", "drop-shadow-"] {
                assert!(
                    !code.contains(forbidden),
                    "{name} adds {forbidden} to a repeated row"
                );
            }
        }
    }
}

/// Inline GIFs animate only on the rows the list has on screen: the list
/// reports its range up the alias chain and the GIF tick walks only that.
#[test]
fn inline_gifs_animate_only_visible_rows() {
    let list = include_str!("../../../ui/chat/message_list.slint");
    assert!(list.contains("let first = root.seen-top;"));
    assert!(list.contains("let last = Math.min(self.bottom-row(), root.messages.length - 1);"));
    assert!(list.contains("root.first-visible-row = first;"));
    assert!(list.contains("root.last-visible-row = last;"));
    let layout = include_str!("../../../ui/chat/chat_layout.slint");
    assert!(layout.contains("last-visible-row <=> root.message-last-visible-row;"));
    let app = include_str!("../../../ui/chat/app_conversation_layout.slint");
    assert!(app.contains("message-last-visible-row <=> root.message-last-visible-row;"));
    let gifs = include_str!("../src/bin_ui/gif_state/inline.rs");
    // Since cd18c496 the tick walks the visible rows plus a small admission
    // margin (`rows_to_admit`) and animates only the visible ones.
    assert!(
        gifs.contains("for index in rows {")
            && gifs.contains("fn rows_to_admit(")
            && gifs.contains("animate.as_ref().is_some_and(|rows| rows.contains(&index))"),
        "the tick must walk only the visible rows"
    );
    assert!(
        gifs.contains("fn rows_to_animate("),
        "the range (and its -1 sentinel) is unit-tested there"
    );
    // A conversation that starts loading has no rows on screen yet.
    assert!(squash(list).contains("root.first-visible-row = 0; root.last-visible-row = -1;"));
    assert!(
        !gifs.contains("for msg_idx in 0..msg_count"),
        "a whole-model scan per tick is back"
    );
}

/// Chrome over the message list receives the scrolling signal while keeping
/// its optical treatment steady.
#[test]
fn chrome_over_the_list_pauses_backdrop_while_scrolling() {
    // Since f997bbaa the material no longer fades while paused: it stays
    // visually constant so a settling list cannot expose readable text behind
    // the chrome (glass_surface.slint, `backdrop-paused` doc). The scrolling
    // signal is still wired to every surface below.
    let glass = squash(include_str!("../../../ui/components/glass_surface.slint"));
    assert!(glass.contains("in property <bool> backdrop-paused: false;"));
    let marker = "if root.material-enabled && Appearance.glass-effects: Backdrop {";
    let start = glass.find(marker).expect("backdrop layer");
    let backdrop = block_around(&glass, start + marker.len(), 1);
    assert!(
        !backdrop.contains("backdrop-paused"),
        "blur/saturation/refraction must not change while the list scrolls"
    );
    let list = include_str!("../../../ui/chat/message_list.slint");
    assert!(list.contains("out property <bool> scrolling: false;"));
    assert!(
        list.contains("scrolling: root.scrolling;")
            && include_str!("../../../ui/chat/message_list_overlays.slint")
                .contains("backdrop-paused: root.scrolling;"),
        "jump pill"
    );
    let layout = include_str!("../../../ui/chat/chat_layout.slint");
    for marker in [
        "if !root.hide-header: ChatHeader {",
        "if root.composer-notice != \"\": GlassSurface {",
        "composer := MessageComposer {",
    ] {
        let start = layout.find(marker).expect("chat chrome element");
        let chrome = block_around(layout, start + marker.len(), 1);
        assert!(
            chrome.contains("backdrop-paused: message-list.scrolling;"),
            "{marker}"
        );
    }
    // The pinned bar is a solid card with plain controls.
    let pinned = include_str!("../../../ui/chat/pinned_bar.slint");
    assert!(layout.contains("if root.has-pinned-messages: PinnedBar {"));
    assert!(pinned.contains("PinnedBar inherits Rectangle {"));
    assert!(pinned.contains("background: Colors.surface-card;"));
    assert!(!pinned.contains("GlassSurface") && !pinned.contains("Backdrop"));
    for (pos, marker) in pinned.match_indices("HeaderButton {") {
        assert!(block_around(pinned, pos + marker.len(), 1).contains("plain: true;"));
    }
    let header = include_str!("../../../ui/chat/chat_header.slint");
    assert_eq!(
        header.matches("HeaderButton {").count(),
        header
            .matches("backdrop-paused: root.backdrop-paused;")
            .count(),
        "every header button samples the header's backdrop too"
    );
    // The selection bar replaces the header over the same list, from the window root.
    assert!(layout.contains("out property <bool> list-scrolling: message-list.scrolling;"));
    let app = include_str!("../../../ui/chat/app_conversation_layout.slint");
    assert!(
        app.contains(
            "changed list-scrolling => { root.chat-list-scrolling = self.list-scrolling; }"
        )
    );
    let shell = include_str!("../../../ui/main_chat_shell.slint");
    assert!(
        shell.contains("backdrop-paused: ChatPane.chat-list-scrolling;"),
        "selection bar"
    );
    let bar = include_str!("../../../ui/chat/selection_bar.slint");
    assert_eq!(
        bar.matches("HeaderButton {").count(),
        bar.matches("backdrop-paused: root.backdrop-paused;")
            .count(),
        "every selection-bar button pauses with the bar"
    );
    // Raised composer surfaces also sample the backdrop. Verify each element
    // directly so adding a surface cannot mask a missing recording-button binding.
    // The recording panel is its own component and takes the composer's flag
    // as `surface-backdrop-paused`.
    let composer = include_str!("../../../ui/chat/message_composer.slint");
    let recording = include_str!("../../../ui/chat/composer_recording_panel.slint");
    for (src, marker, binding) in [
        (
            composer,
            "GlassSurface {",
            "backdrop-paused: root.backdrop-paused;",
        ),
        (
            composer,
            "ComposerRecordingPanel {",
            "surface-backdrop-paused: root.backdrop-paused;",
        ),
        (
            recording,
            "GlassSurface {",
            "backdrop-paused: root.surface-backdrop-paused;",
        ),
    ] {
        let elements: Vec<_> = src.match_indices(marker).collect();
        assert!(!elements.is_empty(), "composer must exercise {marker}");
        for (pos, _) in elements {
            let element = block_around(src, pos + marker.len(), 1);
            assert!(
                element.contains(binding),
                "composer {marker} at {pos} must pause with the composer"
            );
        }
    }
    // Cancel and send share the panel's glass. Neither samples its own backdrop.
    let marker = "GlassSurface {";
    let panel = block_around(recording, recording.find(marker).unwrap() + marker.len(), 1);
    assert_eq!(panel.matches("IconAction {").count(), 2);
    assert!(
        panel.contains("VoiceRecording.cancel();") && panel.contains("VoiceRecording.finish();")
    );
    assert!(!recording.contains("HeaderButton") && !recording.contains("Backdrop {"));
    let action = include_str!("../../../ui/components/icon_action.slint");
    assert!(!action.contains("GlassSurface") && !action.contains("Backdrop"));
}

/// Static typing labels replaced the three animated dots. An infinite
/// animation on a clipped row used to keep a frame running every vsync.
#[test]
fn typing_dots_animate_only_while_drawn() {
    for (name, src) in [
        (
            "channel",
            include_str!("../../../ui/sidebar/channel_list_item.slint"),
        ),
        ("dm", include_str!("../../../ui/sidebar/dm_list_item.slint")),
        (
            "private group",
            include_str!("../../../ui/sidebar/private_group_list_item.slint"),
        ),
    ] {
        let marker = "if root.is-typing: Text {";
        let start = src
            .find(marker)
            .unwrap_or_else(|| panic!("{name} typing label"));
        let label = block_around(src, start + marker.len(), 1);
        assert!(
            label.contains(r#"@tr("typing")"#) && label.contains("overflow: elide;"),
            "{name} row"
        );
        let preview = if name == "dm" {
            "if !root.is-typing: Rectangle {"
        } else {
            r#"if !root.is-typing && root.last-message != "": Rectangle {"#
        };
        let start = src.find(preview).expect("preview when not typing");
        assert!(
            block_around(src, start + preview.len(), 1).contains("root.last-message"),
            "{name} preview"
        );
        for binding in [
            "dot-opacity(",
            "iteration-count:",
            "animation-tick()",
            "Timer {",
        ] {
            assert!(!src.contains(binding), "{name} row reintroduced {binding}");
        }
    }
}

#[test]
fn fine_glass_rim_preserves_shared_childless_material() {
    let materials = include_str!("../../../ui/theme/materials.slint");
    let glass = include_str!("../../../ui/components/glass_surface.slint");
    assert!(
        materials.contains("<physical-length> glass-edge-width: 1phx;"),
        "rim must stay one physical pixel at every DPI"
    );
    let rim = materials
        .split("<brush> glass-edge:")
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    assert!(
        rim.contains("Appearance.dark"),
        "rim must adapt to the theme"
    );
    assert!(
        rim.contains("#ffffff00"),
        "rim must fade away between its highlights"
    );
    assert!(!materials.contains("inner-edge") && !glass.contains("inner-edge"));
    assert_eq!(
        glass.matches("border-width:").count(),
        1,
        "a second stroke makes the rim look thick"
    );
    let private = glass.split("export component GlassSurface").next().unwrap();
    assert!(private.contains("component GlassMaterial inherits Rectangle"));
    assert!(
        !private.lines().any(|line| line.trim() == "@children"),
        "MEM1: material must remain childless"
    );
    let marker = "GlassMaterial {";
    let instance = squash(block_around(
        glass,
        glass.find(marker).unwrap() + marker.len(),
        1,
    ));
    assert!(instance.contains("x: 0; y: 0;"));
    assert!(instance.contains("group: root.group;"));
}

#[test]
fn secondary_chrome_exposes_its_shared_material() {
    let pinned = include_str!("../../../ui/chat/pinned_bar.slint");
    assert!(pinned.contains("background: Colors.surface-card;"));
    assert!(pinned.contains("border-radius: Spacing.radius-panel;"));
    assert!(!pinned.contains("drop-shadow-"));
    for src in [
        include_str!("../../../ui/components/emoji_picker.slint"),
        include_str!("../../../ui/components/gif_picker.slint"),
        include_str!("../../../ui/chat/message_composer.slint"),
    ] {
        assert!(
            !src.contains("background: Colors.background;"),
            "opaque chrome masks its glass shell"
        );
    }
    let chat = include_str!("../../../ui/chat/chat_layout.slint");
    let marker = "picker-drawer := GlassSurface {";
    let drawer = block_around(chat, chat.find(marker).unwrap() + marker.len(), 1);
    assert!(drawer.contains(
        "material-tint: Appearance.glass-effects ? Materials.regular : Colors.surface-card;"
    ));
    assert!(drawer.contains("popup-rim: true;"));
    assert!(drawer.contains("border-radius: Spacing.radius-panel;"));
    assert!(drawer.contains("embedded: true;"));
    let gif = include_str!("../../../ui/components/gif_picker.slint");
    assert!(gif.contains("GifPicker inherits Rectangle"));
    let reaction = include_str!("../../../ui/chat/reaction_picker.slint");
    assert!(
        reaction.contains("draw-surface: false;"),
        "embedded emoji picker must not stack glass"
    );
    // The list's overlays and row chips are their own files since d97fe91d.
    let list = concat!(
        include_str!("../../../ui/chat/message_list.slint"),
        include_str!("../../../ui/chat/message_list_overlays.slint"),
        include_str!("../../../ui/chat/message_row_separators.slint"),
        include_str!("../../../ui/chat/message_list_states.slint"),
    );
    assert_eq!(
        list.matches("GlassSurface {").count(),
        1,
        "only the jump capsule floats over the list"
    );
    assert!(list.contains("export component MessageScrollPill inherits GlassSurface {"));
    // Date chips are transparent with a rim: no grey control fill
    // (docs/design-language.md, Controls).
    let separators = include_str!("../../../ui/chat/message_row_separators.slint");
    let (_, date) = separators
        .split_once("export component DateSeparator")
        .unwrap();
    assert!(date.contains("background: transparent;"));
    assert!(date.contains("border-color: Colors.border;"));
    // The unread label sits between two rules. Only the history retry has a fill.
    let marker = "export component UnreadDivider inherits HorizontalLayout {";
    let unread = block_around(
        separators,
        separators.find(marker).unwrap() + marker.len(),
        1,
    );
    assert_eq!(unread.matches("background: Colors.border;").count(), 2);
    assert_eq!(unread.matches("background:").count(), 2);
    assert!(unread.contains("color: Colors.primary;"));
    let marker = "export component MessageHistoryError inherits Rectangle {";
    let retry = block_around(list, list.find(marker).unwrap() + marker.len(), 1);
    assert!(retry.contains("background: Materials.regular;"));
    assert_eq!(list.matches("background: Materials.regular;").count(), 1);
    assert!(!list.contains("Colors.action-fill.with-alpha(0.97)"));
    let profile = include_str!("../../../ui/modals/user_profile.slint");
    assert!(profile.contains("height: parent.height - self.y;"));
    assert!(profile.contains(
        "padding-top: root.mobile-mode ? profile-header.height + Spacing.sm * 2 : Spacing.none;"
    ));
    let account = include_str!("../../../ui/settings/account_menu.slint");
    assert!(account.contains("floating-content: root.mobile-mode;"));
    assert!(account.contains("y: root.mobile-mode ? -menu-body.chrome-inset : 0px;"));
    assert!(
        !account.contains("absolute-position"),
        "content-sized menus must not derive their padding from their own layout position"
    );
}

/// Match a method chain only inside the intended function, across rustfmt wraps.
fn compact_function(source: &str, signature: &str) -> String {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("missing {signature}"));
    let body = start + source[start..].find('{').expect("function body") + 1;
    block_around(source, body, 1).split_whitespace().collect()
}

/// `src` with every whitespace run collapsed to one space, so a source pin
/// survives reindentation and rewrapping.
fn squash(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

// POLISH1: keep layout rhythm and ordinary controls in the shared primitives.
// These are source checks so they also cover screens absent from the headless
// fixture, without needing every account/channel/call state to be constructed.
fn raw_layout_spacing(src: &str) -> Vec<String> {
    let code = src
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let mut findings = Vec::new();
    for (at, _) in code.match_indices(':') {
        let property = code[..at]
            .trim_end()
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .next()
            .unwrap_or("");
        if !matches!(
            property,
            "spacing"
                | "padding"
                | "padding-left"
                | "padding-right"
                | "padding-top"
                | "padding-bottom"
        ) {
            continue;
        }
        let value = code[at + 1..].split(';').next().unwrap_or("");
        if value
            .match_indices("px")
            .any(|(i, _)| i > 0 && value.as_bytes()[i - 1].is_ascii_digit())
        {
            findings.push(format!("{property}: {}", value.trim()));
        }
    }
    findings
}

#[test]
fn screen_layout_spacing_uses_tokens() {
    assert!(
        !raw_layout_spacing("HorizontalLayout { spacing: 6px; padding-left: wide ? 8px : 0px; }")
            .is_empty()
    );
    assert!(
        raw_layout_spacing("// spacing: 8px;\nspacing: Spacing.sm; letter-spacing: 1px;")
            .is_empty()
    );
    let mut findings = Vec::new();
    for (name, src) in all_slint_sources() {
        if name.starts_with("theme/") {
            continue;
        }
        for property in raw_layout_spacing(&src) {
            findings.push(format!("ui/{name}: {property}"));
        }
    }
    assert!(
        findings.is_empty(),
        "Layout spacing must use Spacing tokens:\n{}",
        findings.join("\n")
    );
}

#[test]
fn screens_do_not_define_private_button_families() {
    let mut findings = Vec::new();
    for (name, src) in all_slint_sources() {
        if name.starts_with("components/") || name.starts_with("theme/") {
            continue;
        }
        let code = src
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let words: Vec<_> = code.split_whitespace().collect();
        for pair in words.windows(2) {
            if pair[0] == "component" && pair[1].ends_with("Button") {
                findings.push(format!(
                    "ui/{name}: private {} — use Button, HeaderButton or IconAction",
                    pair[1]
                ));
            }
        }
        for import in code
            .split(';')
            .filter(|part| part.contains("std-widgets.slint"))
        {
            if import
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == "Button")
            {
                findings.push(format!(
                    "ui/{name}: platform Button bypasses the shared family"
                ));
            }
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn polish_shared_controls_and_rc28_regressions() {
    let sources = all_slint_sources();
    let source = |name: &str| {
        sources
            .iter()
            .find(|(path, _)| path == name)
            .unwrap()
            .1
            .as_str()
    };
    let button = source("components/button.slint");
    assert!(button.contains("pressed: touch.pressed && !root.disabled && !root.loading"));
    assert!(
        button.contains("root.touch ? max(Spacing.touch-target-min")
            && button.contains("root.size == \"small\" ? 36px")
            && button.contains("Spacing.radius-md")
            && button.contains("root.variant == \"icon\" ? self.height / 2")
    );
    assert!(button.contains("overflow: elide;") && button.contains("accessible-action-default"));
    let toggle = source("components/toggle.slint");
    assert!(
        // Full touch-height hit target around the track since 67e4ab53.
        toggle.contains("height: Spacing.touch-target-min;")
            && toggle.contains("background: Colors.on-action;")
    );
    let icons = source("components/icon_action.slint");
    assert!(
        icons.contains("max(Spacing.touch-target-min, root.size)")
            && icons.contains("enabled: root.enabled;")
    );
    let checkbox = source("components/checkbox.slint");
    assert!(
        checkbox.contains("width: Spacing.touch-target-min;")
            && checkbox.contains("height: Spacing.touch-target-min;")
    );
    assert!(
        source("components/emoji_picker.slint")
            .contains("viewport-width: categories.preferred-width;")
    );
    let picker = source("chat/reaction_picker.slint");
    assert!(picker.contains("max-picker-width: picker-shell.width;"));
    // The quick row is taller on touch (9d055847); the picker gets the rest.
    assert!(picker.contains(
        "max-picker-height: max(0px, picker-shell.height - root.quick-row-height - Spacing.stroke);"
    ));
    // D3 and the notification-inbox portion of D9 were already migrated to
    // the shared shell before this pass; protect the title and that route.
    assert!(source("settings/account_menu.slint").contains(r#"title: @tr("Profile");"#));
    assert!(source("server_records/screen.slint").contains("Modal {"));
    assert!(source("components/modal.slint").contains("title: root.title;"));
    // D4: a modal scrim must sort above the conversation's floating controls.
    assert!(source("chat/message_context_menu.slint").contains("z: 10;"));
    // D6: the narrow DM column must retain the word that conveys the status.
    assert!(
        source("chat/chat_header.slint")
            .contains("root.mobile && root.is-dm ? @tr(\"Typing\") : root.typing-indicator")
    );
    // D7: the shared thumb shows overflow on both sides of the visible range.
    let settings = source("settings/settings_screen.slint");
    let strip = source("components/tab_strip.slint");
    let marker = "TabScrollIndicator {";
    let start = settings.find(marker).expect("settings scroll indicator");
    let indicator = block_around(settings, start + marker.len(), 1);
    assert!(
        indicator.contains("visible-width: tabs.width;")
            && indicator.contains("content-width: tabs.viewport-width;")
            && indicator.contains("scroll-offset: -tabs.viewport-x;")
    );
    let strip = squash(strip);
    assert!(strip.contains("visible: root.content-width > root.visible-width;"));
    assert!(strip.contains("x: clamp(root.scroll-offset, 0px, max(0px, root.content-width - root.visible-width)) * root.width / max(Spacing.xxs, root.content-width);"));
    assert!(strip.contains(
        "width: root.visible-width * root.width / max(Spacing.xxs, root.content-width);"
    ));
    // Compact tabs still use Button's selected tint through StripTab.
    assert!(strip.contains("component StripTab inherits Button {"));
    let marker = "component SectionTab inherits StripTab {";
    let start = settings.find(marker).expect("shared settings tab control");
    let tab = block_around(settings, start + marker.len(), 1);
    assert!(tab.contains(r#"variant: "ghost";"#));
    assert!(tab.contains("selected: self.active == self.section;"));
    assert!(squash(button).contains("else if selected { Colors.tint-strong"));
}

/// D10: every call entry point delegates duration to the core connected clock.
#[test]
fn call_duration_uses_core_connection_time() {
    let timers = include_str!("../src/bin_ui/features/calls/timers.rs");
    assert!(timers.contains("ui_ctx.call_room_snapshot().await"));
    assert!(timers.contains("call.duration_seconds()"));
    assert!(!timers.contains("SystemTime") && !timers.contains("started_at_ns"));
    assert!(
        timers.contains("stop.load(Ordering::Relaxed)"),
        "a late snapshot must not restart a stopped timer"
    );
    for source in [
        include_str!("../src/bin_ui/features/calls/outgoing.rs"),
        include_str!("../src/bin_ui/features/calls/incoming.rs"),
        include_str!("../src/bin_ui/features/calls/key_exchange.rs"),
    ] {
        assert!(source.contains("start_call_timer(&w, ui_ctx.clone())"));
        assert!(
            !source.contains("start_call_timer(&w, Some(")
                && !source.contains("start_call_timer(&w, None)")
        );
    }
    let active = include_str!("../src/bin_ui/features/calls/active.rs");
    assert!(
        active.contains("ctx.end_active_call().await"),
        "hangup duration must also come from core"
    );
    let worker = [
        include_str!("../../chatter-core/src/services/call_worker/lifecycle.rs"),
        include_str!("../../chatter-core/src/services/call_worker/actor.rs"),
    ]
    .concat();
    assert!(
        squash(&worker).contains("if encryption_root_key == &[0u8; 32] { call.ring();"),
        "a DM room alone is not an answered call"
    );
    assert!(
        worker.contains("derive_call_handle(state) == call && state.call.connected_at.is_none()"),
        "only the matching first answer starts the core clock"
    );
}

/// Owner decision 2026-10-04: a Shield toggle on the sign-in and create-account
/// screens, so an account can be made and used over the onion service without
/// the server ever seeing the device's IP. It must be the chat list's Shield
/// control (HeaderButton + onion glyph), disabled where the build cannot
/// route over Tor, and must reach core's fail-closed `set_shield_before_login`.
#[test]
fn shield_toggle_on_sign_in_and_create_account() {
    use slint::ComponentHandle;
    use std::{cell::Cell, rc::Rc};

    for (page, src) in [
        ("login", include_str!("../../../ui/pages/login.slint")),
        ("register", include_str!("../../../ui/pages/register.slint")),
        (
            "link-device",
            include_str!("../../../ui/pages/link_device.slint"),
        ),
    ] {
        assert!(
            src.contains("ShieldOnboardingToggle {"),
            "the {page} page lost its Shield toggle"
        );
    }
    let toggle = include_str!("../../../ui/anon_mode/shield_onboarding.slint");
    let sidebar = include_str!("../../../ui/sidebar/sidebar_footer.slint");
    assert!(
        toggle.contains("HeaderButton {")
            && toggle.contains("icon: Icons.onion;")
            && sidebar.contains("SidebarShieldToggle inherits HeaderButton {")
            && sidebar.contains("icon: Icons.onion;"),
        "the sign-in Shield must reuse the chat-list Shield control"
    );
    let glue = include_str!("../src/bin_ui/features/auth/shield.rs");
    assert!(glue.contains("set_shield_available(ui_ctx.shield_available())"));
    assert!(glue.contains("ui_ctx.set_shield_before_login("));

    require_element_queries();
    let w = boot();
    w.window().set_size(slint::LogicalSize::new(400.0, 1000.0));
    let hits = Rc::new(Cell::new(0));
    let counter = hits.clone();
    let weak = w.as_weak();
    w.global::<AnonMode>().on_toggle_before_login(move || {
        counter.set(counter.get() + 1);
        // Mirror the successful core response without starting Tor.
        let window = weak.upgrade().expect("live onboarding window");
        let mode = window.global::<AnonMode>();
        mode.set_enabled(!mode.get_enabled());
    });

    for view in ["login", "register", "link-device"] {
        w.set_current_view(view.into());
        settle_view_handoff();
        if view == "register" {
            let enter = |label: &str, value: &str| {
                use slint::platform::WindowEvent;
                testing::ElementHandle::find_by_accessible_label(&w, label)
                    .find(|e| e.accessible_role() == Some(testing::AccessibleRole::TextInput))
                    .unwrap_or_else(|| panic!("missing registration field {label}"))
                    .mock_single_click(slint::platform::PointerEventButton::Left);
                for c in value.chars() {
                    let text = slint::SharedString::from(c.to_string());
                    w.window()
                        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    w.window().dispatch_event(WindowEvent::KeyReleased { text });
                }
            };
            let advance = |title: &str| {
                testing::ElementHandle::find_by_accessible_label(&w, "Continue")
                    .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Button))
                    .expect("registration Continue button")
                    .mock_single_click(slint::platform::PointerEventButton::Left);
                settle_view_handoff();
                assert!(
                    testing::ElementHandle::find_by_accessible_label(&w, title)
                        .next()
                        .is_some(),
                    "Continue did not reach {title}"
                );
            };
            enter("Display name", "Test User");
            enter("Username", "testuser");
            advance("Secure your account");
            enter("Password", "WizardFixture42");
            enter("Confirm password", "WizardFixture42");
            // boot() has no core password scorer.
            w.global::<chatter_ui::AuthFlow>()
                .set_register_password_strength(4);
            advance("Create recovery PIN");
            enter("Create a PIN (8+ characters)", "Fixture83Test");
            enter("Confirm PIN", "Fixture83Test");
            advance("Connect to your server");
        }
        // No onion service in the build: offered, but disabled.
        w.global::<AnonMode>().set_shield_available(false);
        let off = testing::ElementHandle::find_by_accessible_label(
            &w,
            "Shield unavailable: this build has no Tor onion service",
        )
        .next()
        .unwrap_or_else(|| panic!("no Shield control on the {view} screen"));
        assert_eq!(off.accessible_enabled(), Some(false));
        let before = hits.get();
        off.invoke_accessible_default_action();
        assert_eq!(
            hits.get(),
            before,
            "a disabled Shield must not toggle ({view})"
        );

        w.global::<AnonMode>().set_shield_available(true);
        testing::ElementHandle::find_by_accessible_label(
            &w,
            "Shield off - tap to connect over Tor",
        )
        .next()
        .unwrap_or_else(|| panic!("Shield not offered on the {view} screen"))
        .mock_single_click(slint::platform::PointerEventButton::Left);
        assert_eq!(hits.get(), before + 1, "enable Shield on {view}");
        assert!(w.global::<AnonMode>().get_enabled());
        let direct_url = || {
            testing::ElementHandle::find_by_accessible_label(&w, "Direct server URL")
                .next()
                .is_some()
        };
        if view == "register" {
            assert!(!direct_url(), "direct server field still visible in Shield");
        }
        testing::ElementHandle::find_by_accessible_label(&w, "Shield on - tap to turn off")
            .next()
            .unwrap_or_else(|| panic!("Shield state not reflected on {view}"))
            .invoke_accessible_default_action();
        assert_eq!(hits.get(), before + 2, "disable Shield on {view}");
        assert!(!w.global::<AnonMode>().get_enabled());
        if view == "register" {
            assert!(
                direct_url(),
                "missing direct server field after leaving Shield"
            );
        }
    }
}

/// Owner, 2026-10-05: "Remove the video-call button from the header and put it
/// in the ⋯ menu." Voice call stays in the row; ⋯ opens a menu holding Video
/// call (and Conversation settings where the conversation has them), and its
/// Video call row starts the same call the header button used to.
#[test]
fn video_call_lives_in_the_header_more_menu() {
    use chatter_ui::ConversationKind;
    use chatter_ui::bin_ui::features::back;
    use slint::ComponentHandle;
    require_element_queries();

    let header = include_str!("../../../ui/chat/chat_header.slint");
    assert!(
        !header.contains("Icons.video"),
        "the header row draws a video-call button again"
    );
    assert!(
        !header.contains("video-call-clicked"),
        "the header still emits video-call-clicked"
    );

    // Core: calls only in channels and friend DMs; settings everywhere but
    // an anonymous DM.
    let core = include_str!("../../chatter-core/src/client/auth_state.rs");
    assert!(
        core.contains("let can_call = matches!(kind, Kind::Channel | Kind::ServerDm)")
            && core.contains("can_open_settings: matches!(kind, Kind::Channel | Kind::ServerDm | Kind::AnonGroup),"),
        "core's header capabilities changed; update the table below"
    );

    let w = boot();
    back::wire(&w);
    // Channels and friend DMs are an account's. Signed out, the mesh-only
    // strip (ui/components/mesh_only_bar.slint) floats over the header and
    // takes the tap meant for ⋯.
    w.global::<chatter_ui::AuthFlow>().set_is_signed_in(true);
    let started = std::rc::Rc::new(std::cell::Cell::new(0));
    let s = started.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_start_video_call(move || s.set(s.get() + 1));
    let opened_settings = std::rc::Rc::new(std::cell::Cell::new(0));
    let o = opened_settings.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_chat_settings_clicked(move || o.set(o.get() + 1));
    w.set_current_view("main".into());
    settle_view_handoff();

    let button = |w: &MainWindow, label: &str| {
        testing::ElementHandle::find_by_accessible_label(w, label)
            .find(|e| e.accessible_role() == Some(testing::AccessibleRole::Button))
    };
    let click = |w: &MainWindow, label: &str| {
        // The exiting menu absorbs touches until its closing animation ends.
        if label == "More options" {
            settle_view_handoff();
        }
        button(w, label)
            .unwrap_or_else(|| panic!("no {label:?} button"))
            .mock_single_click(slint::platform::PointerEventButton::Left);
    };

    // Phone DM and two-pane channel keep Voice call in the row and Video
    // call only behind ⋯. Secret chats (anon group, anon DM) have no calls
    // at all (owner decision 2026-10-10): neither the row nor the menu.
    for (phone, kind, name, settings_row, calls) in [
        (true, ConversationKind::ServerDm, "Bob", true, true),
        (false, ConversationKind::Channel, "general", true, true),
        (false, ConversationKind::AnonGroup, "Group", true, false),
        (true, ConversationKind::AnonDm, "Anon", false, false),
    ] {
        w.set_is_mobile_platform(phone);
        w.window().set_size(if phone {
            slint::LogicalSize::new(400.0, 800.0)
        } else {
            slint::LogicalSize::new(1000.0, 800.0)
        });
        w.global::<chatter_ui::ChatPane>()
            .set_conversation_kind(kind);
        // The header renders what core's conversation_actions decides
        // (eeef4563; rule pinned below), which needs stored conversations
        // this fixture does not have — so hand the header those two answers.
        w.global::<chatter_ui::ChatPane>()
            .set_header_can_call(calls);
        w.global::<chatter_ui::ChatPane>()
            .set_header_can_open_settings(settings_row);
        w.global::<chatter_ui::ChatPane>()
            .set_channel_name(name.into());
        w.global::<chatter_ui::SidebarPane>()
            .set_mobile_show_chat(true);
        slint::platform::update_timers_and_animations();
        // A phone pushes the chat from a one-frame timer (3cf2b504), then
        // animates it in; let both run as the frames after the tap would: the
        // timer fires on the first tick and the slide only moves on the next.
        for _ in 0..2 {
            testing::mock_elapsed_time(std::time::Duration::from_millis(1000));
            slint::platform::update_timers_and_animations();
        }

        assert_eq!(
            button(&w, "Voice call").is_some(),
            calls,
            "{kind:?}: Voice call in the header"
        );
        assert!(
            button(&w, "Video call").is_none(),
            "{kind:?}: video call is still in the header row"
        );
        click(&w, "More options");
        assert_eq!(
            w.get_active_modal().as_str(),
            "chat-menu",
            "{kind:?}: ⋯ did not open the menu"
        );
        assert_eq!(
            button(&w, "Conversation settings").is_some(),
            settings_row,
            "{kind:?}: Conversation settings row"
        );
        if calls {
            let before = started.get();
            click(&w, "Video call");
            // A channel video call rings every member, so it asks first
            // (76941dc4); a DM starts at once.
            if kind == ConversationKind::Channel {
                let pane = w.global::<chatter_ui::ChatPane>();
                assert!(
                    pane.get_call_confirm_open() && pane.get_call_confirm_video(),
                    "{kind:?}: the menu's Video call did not ask before ringing everyone"
                );
                assert_eq!(started.get(), before, "{kind:?}: rang before confirming");
                slint::platform::update_timers_and_animations();
                click(&w, "Start call");
                assert!(
                    !pane.get_call_confirm_open(),
                    "{kind:?}: confirm stayed open"
                );
            }
            assert_eq!(
                started.get(),
                before + 1,
                "{kind:?}: the menu's Video call did not start a video call"
            );
            assert_eq!(
                w.get_active_modal().as_str(),
                "none",
                "{kind:?}: the menu stayed open over the call"
            );
        } else {
            assert!(
                button(&w, "Video call").is_none(),
                "{kind:?}: a secret chat offers a video call"
            );
            w.global::<chatter_ui::ModalHostState>()
                .set_modal_stack(slint::ModelRc::new(slint::VecModel::from(Vec::<
                    slint::SharedString,
                >::new(
                ))));
        }

        if settings_row {
            click(&w, "More options");
            let before = opened_settings.get();
            click(&w, "Conversation settings");
            assert_eq!(
                opened_settings.get(),
                before + 1,
                "{kind:?}: settings row did nothing"
            );
            w.global::<chatter_ui::ModalHostState>()
                .set_modal_stack(slint::ModelRc::new(slint::VecModel::from(Vec::<
                    slint::SharedString,
                >::new(
                ))));
        }

        // Back closes the menu like any other layer.
        click(&w, "More options");
        assert_eq!(w.get_active_modal().as_str(), "chat-menu", "{kind:?}");
        assert!(back::handle_back(&w));
        assert_eq!(w.get_active_modal().as_str(), "none");
    }
}

/// The call view and compact return banner agree on actual connection state,
/// including an answered call at 0:00 and a pre-populated ringing roster.
#[test]
fn call_banners_use_connection_state_instead_of_roster_or_duration() {
    use slint::ComponentHandle;
    require_element_queries();
    let w = boot();
    w.set_current_view("main".into());
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("Call test".into());
    w.global::<chatter_ui::CallView>()
        .set_active_call_visible(true);
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));
    // The return-to-call bar's clock is a plain Text (label = its text); the
    // call view's is labelled "Call duration" with the text as its value
    // (59ab7eac).
    let shows = |w: &MainWindow, text: &str| {
        testing::ElementHandle::find_by_accessible_label(w, text)
            .next()
            .is_some()
            || testing::ElementHandle::find_by_accessible_label(w, "Call duration")
                .any(|e| e.accessible_value().as_deref() == Some(text))
    };
    let mut data = w.global::<chatter_ui::CallView>().get_active_call_data();
    data.call_id = "test-call".into();
    data.title = "Call test".into();
    data.participant_count = 3;
    data.is_connected = false;
    w.global::<chatter_ui::CallView>()
        .set_active_call_data(data.clone());
    for fullscreen in [true, false] {
        w.global::<chatter_ui::SidebarPane>()
            .set_active_tab(if fullscreen { "chats" } else { "calls" }.into());
        w.global::<chatter_ui::CallView>()
            .set_active_call_fullscreen(fullscreen);
        slint::platform::update_timers_and_animations();
        assert!(
            shows(&w, "Calling…"),
            "ringing roster must not imply an answered call (fullscreen={fullscreen})"
        );
    }
    data.participant_count = 1;
    data.is_connected = true;
    data.duration_seconds = 0;
    w.global::<chatter_ui::CallView>()
        .set_active_call_data(data);
    for fullscreen in [true, false] {
        w.global::<chatter_ui::SidebarPane>()
            .set_active_tab(if fullscreen { "chats" } else { "calls" }.into());
        w.global::<chatter_ui::CallView>()
            .set_active_call_fullscreen(fullscreen);
        slint::platform::update_timers_and_animations();
        assert!(!shows(&w, "Calling…"));
        assert!(
            shows(&w, "0:00"),
            "connected zero-second call must show its clock (fullscreen={fullscreen})"
        );
    }
}

// ── Composer IME composition across conversation switches ─────────────────

/// The persistent no-keyring marker beside the database a client in `dir`
/// will open, written before it is built: the opt-out holds even without the
/// environment overrides.
fn headless_dir(dir: &std::path::Path) {
    let db = chatter_core::system::Directories::with_base_dir(dir.to_path_buf())
        .expect("test directories")
        .database_path();
    std::fs::write(
        db.parent()
            .unwrap()
            .join(chatter_core::system::keyring::NO_KEYRING_MARKER),
        b"",
    )
    .expect("write no-keyring marker");
}

/// A real chat window with a client for the draft store, the composer focused
/// by a click and holding `typed` with the caret `left` characters from the end.
fn composer_with_caret(
    typed: &str,
    left: usize,
) -> (
    tempfile::TempDir,
    std::sync::Arc<chatter_core::client::ChatterClient>,
    MainWindow,
) {
    use slint::ComponentHandle;
    no_keyring();
    enter_test_rt();
    let tmp = tempfile::tempdir().unwrap();
    headless_dir(tmp.path());
    let w = boot();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(tmp.path().to_string_lossy().to_string())
        .build()
        .expect("offline ChatterClient::build");
    chatter_ui::bin_ui::features::composer::wire_text_format(&w);
    w.set_current_view("main".into());
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("A".into());
    w.window().set_size(slint::LogicalSize::new(1000.0, 800.0));
    settle_view_handoff();
    let input = testing::ElementHandle::find_by_accessible_label(&w, "Message input")
        .next()
        .expect("the composer's text input is not in the tree");
    let at = input.absolute_position();
    let size = input.size();
    let position = slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
    let button = slint::platform::PointerEventButton::Left;
    w.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
    w.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
    for ch in typed.chars() {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: ch.to_string().into(),
            });
    }
    for _ in 0..left {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::LeftArrow.into(),
            });
    }
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        typed,
        "precondition: the composer took the keys"
    );
    (tmp, client, w)
}

/// What an input method sends: a composition (`commit: false`) or its commit.
fn ime(w: &MainWindow, text: &str, commit: bool) {
    ime_unpumped(w, text, commit);
    // Between two input events the loop runs change handlers; the mirror the
    // settle reads is one of them.
    slint::platform::update_timers_and_animations();
}

/// The event alone, with no loop iteration after it.
fn ime_unpumped(w: &MainWindow, text: &str, commit: bool) {
    use i_slint_core::input::{InternalKeyEvent, KeyEventType};
    use slint::ComponentHandle;
    let mut event = InternalKeyEvent::default();
    if commit {
        event.event_type = KeyEventType::CommitComposition;
        event.key_event.text = text.into();
    } else {
        event.event_type = KeyEventType::UpdateComposition;
        event.preedit_text = text.into();
    }
    w.window()
        .dispatch_event(i_slint_core::platform::WindowEvent::internal(event));
}

/// Switching conversation mid-composition parked the draft WITHOUT the word
/// being composed (`TextInput.text` excludes it), and the input method later
/// committed that word into the conversation switched TO. The word is spliced
/// in at the caret's byte offset — multi-byte text before it — and the draft
/// parked under the conversation it was typed in.
#[test]
fn switching_conversation_mid_composition_keeps_the_word_in_its_own_draft() {
    let (_tmp, client, w) = composer_with_caret("hélo", 1);
    ime(&w, "ö", false);
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "hélo",
        "precondition: the preedit is not text yet"
    );

    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "B starts empty"
    );

    // The input method finishes the word it was composing. The composition
    // was ended with the switch, so this must land nowhere — above all not
    // in B's draft.
    ime(&w, "ö", true);
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "the old composition was committed into B"
    );

    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "hélöo",
        "A's draft must hold the composed word at the caret, exactly once"
    );
}

/// No composition: a switch takes no focus and parks the text as typed.
#[test]
fn switching_conversation_without_a_composition_leaves_focus_alone() {
    let (_tmp, client, w) = composer_with_caret("hi", 0);
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    {
        use slint::ComponentHandle;
        w.window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "x".into() });
    }
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "x",
        "the composer lost focus on a plain switch"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "hi"
    );
}

/// The chat pane is an `if`: leaving it (a fullscreen call, a phone's Back)
/// destroys the focused TextInput, and Slint sends a dying item no FocusOut,
/// so its preedit vanished. The remounted layout settles what its
/// predecessor was composing into the same conversation's text.
#[test]
fn a_composition_survives_the_chat_pane_being_destroyed() {
    let (_tmp, _client, w) = composer_with_caret("ab", 1);
    ime(&w, "X", false);
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(true);
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Message input")
            .next()
            .is_none(),
        "precondition: a fullscreen call unmounts the chat pane"
    );
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(false);
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Message input")
            .next()
            .is_some()
    );
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "aXb",
        "the composition died with the pane"
    );
    // Settled once: another remount must not insert it again.
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(true);
    testing::ElementHandle::find_by_accessible_label(&w, "Message input").next();
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(false);
    testing::ElementHandle::find_by_accessible_label(&w, "Message input").next();
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "aXb"
    );
}

// ── GIF send bound to the conversation and composer it was picked in ──────

struct GifHarness {
    _tmp: tempfile::TempDir,
    client: std::sync::Arc<chatter_core::client::ChatterClient>,
    w: MainWindow,
    a: chatter_core::domain::ids::ChannelId,
    b: chatter_core::domain::ids::ChannelId,
}

impl GifHarness {
    fn new() -> Self {
        no_keyring();
        let rt = enter_test_rt();
        chatter_ui::init_rt_handle(rt.handle().clone());
        let tmp = tempfile::tempdir().unwrap();
        headless_dir(tmp.path());
        let w = boot();
        let client = chatter_core::client::ChatterClient::builder()
            .data_dir(tmp.path().to_string_lossy().to_string())
            .build()
            .expect("offline ChatterClient::build");
        // Durable send admission keys attempts by the authenticated user.
        // This is in-memory fixture identity only; no login or connection occurs.
        client.testing_set_logged_in(
            chatter_core::domain::ids::UserId::new(),
            1,
            "GIF fixture".into(),
        );
        chatter_ui::bin_ui::features::composer::wire_text_format(&w);
        let h = Self {
            _tmp: tmp,
            client,
            w,
            a: chatter_core::domain::ids::ChannelId::new(),
            b: chatter_core::domain::ids::ChannelId::new(),
        };
        h.client
            .select_conversation(chatter_core::state::ActiveConversation::Channel(h.a));
        chatter_ui::bin_ui::features::composer::switch_composer_draft(
            &h.w,
            &h.client,
            "",
            &h.a.to_string(),
        );
        h
    }

    /// Navigate the way the app does: core state first, then the draft swap.
    fn open(&self, to: chatter_core::domain::ids::ChannelId) {
        let from = match self.client.active_conversation() {
            chatter_core::state::ActiveConversation::Channel(id) => id,
            _ => unreachable!(),
        };
        self.client
            .select_conversation(chatter_core::state::ActiveConversation::Channel(to));
        chatter_ui::bin_ui::features::composer::switch_composer_draft(
            &self.w,
            &self.client,
            &from.to_string(),
            &to.to_string(),
        );
    }

    fn stage(&self, name: &str) {
        let snapshot = self.client.chat_snapshot();
        self.client.add_pending_attachment_for(
            snapshot.active_conversation,
            snapshot.attachment_revision,
            chatter_core::state::PendingAttachment::new(
                chatter_core::domain::ids::AttachmentId::new(),
                name.into(),
                self._tmp.path().join("missing-staged-file").join(name),
                1,
                "image/png".into(),
            ),
        );
    }

    fn staged(&self) -> Vec<String> {
        self.client
            .pending_attachments()
            .into_iter()
            .map(|a| a.filename)
            .collect()
    }

    /// Pick a GIF now; its upload resolves when the returned sender fires.
    fn pick(
        &self,
    ) -> (
        tokio::sync::oneshot::Sender<Result<chatter_core::state::PendingAttachment, String>>,
        tokio::task::JoinHandle<Option<chatter_core::client::ComposerSend>>,
    ) {
        use slint::ComponentHandle;
        let send =
            chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&self.w, &self.client)
                .expect("a GIF can be sent to channel A");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let upload = async move { rx.await.unwrap() };
        let task = test_rt().spawn(
            chatter_ui::bin_ui::features::composer::gif::finish_gif_send(
                self.w.as_weak(),
                self.client.clone(),
                send,
                upload,
            ),
        );
        (tx, task)
    }

    /// The upload resolves; the completion lands on the UI thread.
    fn complete(
        &self,
        tx: tokio::sync::oneshot::Sender<Result<chatter_core::state::PendingAttachment, String>>,
        task: tokio::task::JoinHandle<Option<chatter_core::client::ComposerSend>>,
        upload: Result<chatter_core::state::PendingAttachment, String>,
    ) {
        tx.send(upload).unwrap();
        // Successful fake uploads carry a nonexistent local file. The real
        // attachment service refuses its metadata before any network submission;
        // upload errors return the frozen send directly. Both exercise recovery.
        let failed = test_rt()
            .block_on(task)
            .unwrap()
            .expect("an offline send cannot succeed");
        chatter_ui::bin_ui::features::composer::gif::recover_gif_send(
            &self.w,
            &self.client,
            failed,
        );
    }
}

fn gif_attachment() -> chatter_core::state::PendingAttachment {
    chatter_core::state::PendingAttachment::new(
        chatter_core::domain::ids::AttachmentId::new(),
        "picked.gif".into(),
        Default::default(),
        1,
        "image/gif".into(),
    )
}

/// The GIF send took the caption, the reply and the staged file at the pick
/// and cleared them, as Send does.
#[test]
fn picking_a_gif_freezes_the_composer_into_its_send() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("caption".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_is_replying(true);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender(uuid::Uuid::new_v4().to_string().into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_timestamp("1700000000000".into());
    h.stage("cat.png");

    let send =
        chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).unwrap();
    assert_eq!(
        send.conversation,
        chatter_core::state::ActiveConversation::Channel(h.a)
    );
    assert_eq!(send.text, "caption");
    assert!(send.reply.is_some());
    assert_eq!(send.attachments.len(), 1);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        ""
    );
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    assert!(h.staged().is_empty());
}

/// The download finishes after the user moved to B and started a message
/// there: B's draft and B's staged file are not consumed, nothing is written
/// into B, and A gets its caption back when it is opened again.
#[test]
fn a_gif_completing_after_navigation_never_touches_the_other_chat() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("for A".into());
    h.stage("a.png");
    let (tx, task) = h.pick();

    h.open(h.b);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("for B".into());
    h.stage("b.png");

    h.complete(tx, task, Ok(gif_attachment()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for B",
        "B's draft was consumed or overwritten"
    );
    assert_eq!(
        h.staged(),
        ["b.png"],
        "B's staged file was consumed, or A's landed in B"
    );

    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("".into());
    h.client.clear_pending_attachments();
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for A"
    );
    assert_eq!(
        h.staged(),
        ["a.png", "picked.gif"],
        "A's send came back without its files"
    );
}

/// A newer draft in the same chat is not written over: the failed send is
/// kept, and comes back only once that composer is empty again.
#[test]
fn a_failed_gif_never_overwrites_a_newer_draft_in_its_chat() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("caption".into());
    let (tx, task) = h.pick();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("newer".into());

    h.complete(tx, task, Err("download failed".into()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "newer"
    );
    assert!(h.staged().is_empty(), "a failed download staged nothing");

    // Composer emptied, chat left and re-entered: now there is room.
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("".into());
    h.open(h.b);
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "caption"
    );
}

/// Failing while its own composer is still empty puts it straight back.
#[test]
fn a_failed_gif_in_an_untouched_composer_is_restored_at_once() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("caption".into());
    let (tx, task) = h.pick();
    h.complete(tx, task, Err("download failed".into()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "caption"
    );
}

/// Where a GIF cannot go, picking one consumes nothing.
#[test]
fn a_gif_with_nowhere_to_go_consumes_nothing() {
    let h = GifHarness::new();
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::None);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("keep".into());
    h.stage("keep.png");
    assert!(chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).is_none());
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "keep"
    );
    assert_eq!(h.staged(), ["keep.png"]);
}

/// B open with an EMPTY composer when A's GIF fails: still not B's to have.
#[test]
fn a_gif_failing_while_another_empty_chat_is_open_waits_for_its_own() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("for A".into());
    let (tx, task) = h.pick();
    h.open(h.b);
    h.complete(tx, task, Err("download failed".into()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "A's caption was restored into B"
    );
    assert!(h.staged().is_empty());
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for A"
    );
}

/// A recording started after the pick (the composer looked empty) would send
/// whatever is staged with the voice note: a failed GIF is kept, not restored
/// behind the recording panel.
#[test]
fn a_failed_gif_is_not_restored_under_a_voice_recording() {
    use slint::ComponentHandle;
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("caption".into());
    h.stage("a.png");
    let (tx, task) = h.pick();
    h.w.global::<chatter_ui::VoiceRecording>().set_active(true);
    h.complete(tx, task, Err("download failed".into()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        ""
    );
    assert!(
        h.staged().is_empty(),
        "A's file was staged under the recording"
    );
    h.w.global::<chatter_ui::VoiceRecording>().set_active(false);
    h.open(h.b);
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "caption"
    );
    assert_eq!(h.staged(), ["a.png"]);
}

/// The IME update and the switch in ONE loop iteration: no change-handler
/// pass between them to refresh the mirror the settle reads.
#[test]
fn a_composition_updated_in_the_same_iteration_as_the_switch_is_kept() {
    let (_tmp, client, w) = composer_with_caret("ab", 1);
    ime(&w, "x", false);
    ime_unpumped(&w, "xy", false);
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    ime(&w, "xy", true);
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "the composition leaked into B"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "axyb",
        "a stale mirror parked the old composition"
    );
}

/// An input method replacing existing text with a composition (recomposing a
/// word, or composing over a selection) sends a replacement range relative to
/// the caret, which deletes those bytes; the word then sits where they were.
#[test]
fn a_composition_replacing_text_lands_at_the_right_bytes() {
    use i_slint_core::input::{InternalKeyEvent, KeyEventType};
    use slint::ComponentHandle;
    // Caret after "hé" (byte 3, "é" is two bytes); the range covers "ll".
    let (_tmp, client, w) = composer_with_caret("héllo", 3);
    let mut event = InternalKeyEvent::default();
    event.event_type = KeyEventType::UpdateComposition;
    event.preedit_text = "ß".into();
    event.replacement_range = Some(0..2);
    w.window()
        .dispatch_event(i_slint_core::platform::WindowEvent::internal(event));
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "héo",
        "precondition: the range deleted the replaced bytes"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "héßo"
    );
}

/// The very first composition, switched away from before any loop
/// iteration: the mirror has never been set at all.
#[test]
fn a_first_composition_switched_away_unpumped_is_kept() {
    let (_tmp, client, w) = composer_with_caret("ab", 1);
    ime_unpumped(&w, "x", false);
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    ime(&w, "x", true);
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "the composition leaked into B"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "axb"
    );
}

/// The pane dies mid-composition and, before it is rebuilt, the user opens B,
/// which has a draft of its own: the word goes to A, B's draft is untouched,
/// and the rebuilt pane adds nothing.
#[test]
fn a_composition_lost_with_the_pane_goes_to_its_own_chat_not_the_next() {
    let (_tmp, client, w) = composer_with_caret("ab", 1);
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    w.global::<chatter_ui::ChatPane>()
        .set_composer_text("b draft".into());
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "ab"
    );
    // Reopening A restores its draft with the caret at the end (dcfe24b6),
    // so the word composes after "ab", not where the caret was before B.
    ime(&w, "X", false);
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(true);
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Message input")
            .next()
            .is_none()
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "A", "B");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "b draft"
    );
    w.global::<chatter_ui::CallView>()
        .set_active_call_fullscreen(false);
    assert!(
        testing::ElementHandle::find_by_accessible_label(&w, "Message input")
            .next()
            .is_some()
    );
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "b draft",
        "the dead pane's word landed in B"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(&w, &client, "B", "A");
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "abX"
    );
}

/// Core has moved to B but the draft watcher has not swapped the composer
/// yet: a GIF picked now would carry A's caption to B. Refused, nothing taken.
#[test]
fn a_gif_picked_mid_switch_is_refused() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("for A".into());
    h.stage("a.png");
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(h.b));
    assert!(chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).is_none());
    assert_eq!(
        h.w.get_toast_message().as_str(),
        "The conversation is changing. Nothing was sent.",
        "refusal must come from composer ownership, not failed admission"
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for A"
    );
    assert!(h.staged().is_empty(), "B must not inherit A's tray");
    // The core switch already parked A's file; refusal must leave it intact.
    chatter_ui::bin_ui::features::composer::switch_composer_draft(
        &h.w,
        &h.client,
        &h.a.to_string(),
        &h.b.to_string(),
    );
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for A"
    );
    assert_eq!(h.staged(), ["a.png"]);
}

/// The GIF fails just after core moved back to A but before the watcher
/// swapped the composer, which still shows B: not restored into B (where the
/// swap would then park it under B), but kept for A.
#[test]
fn a_gif_failing_mid_switch_is_not_restored_into_the_old_composer() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("for A".into());
    let (tx, task) = h.pick();
    h.open(h.b);
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(h.a));
    h.complete(tx, task, Err("download failed".into()));
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "A's caption landed in B's composer"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(
        &h.w,
        &h.client,
        &h.b.to_string(),
        &h.a.to_string(),
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "for A"
    );
    chatter_ui::bin_ui::features::composer::switch_composer_draft(
        &h.w,
        &h.client,
        &h.a.to_string(),
        &h.b.to_string(),
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "",
        "A's caption was parked under B"
    );
}

/// Send while a word is composed mid-line: it goes out where it is drawn,
/// at the caret, not appended to the end.
#[test]
fn sending_mid_composition_sends_the_word_at_the_caret() {
    use slint::ComponentHandle;
    let (_tmp, _client, w) = composer_with_caret("ac", 1);
    let sent = std::rc::Rc::new(std::cell::RefCell::new(None));
    let sink = sent.clone();
    w.global::<chatter_ui::ChatPane>().on_send(move |text| {
        *sink.borrow_mut() = Some(text.to_string());
        true
    });
    ime(&w, "b", false);
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Return.into(),
        });
    assert_eq!(sent.borrow().as_deref(), Some("abc"));
}

#[test]
fn refused_send_keeps_the_midline_composition_and_draft() {
    use slint::ComponentHandle;
    let (_tmp, _client, w) = composer_with_caret("ac", 1);
    let sent = std::rc::Rc::new(std::cell::RefCell::new(None));
    let sink = sent.clone();
    w.global::<chatter_ui::ChatPane>().on_send(move |text| {
        *sink.borrow_mut() = Some(text.to_string());
        false
    });
    ime(&w, "b", false);
    w.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed {
            text: slint::platform::Key::Return.into(),
        });
    assert_eq!(sent.borrow().as_deref(), Some("abc"));
    w.invoke_settle_composer();
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "abc",
        "refusal erased the unsent word"
    );
}

#[test]
fn ordinary_send_mid_switch_refuses_without_taking_the_new_chats_tray_or_reply() {
    let h = GifHarness::new();
    let _guard = test_rt().enter();
    chatter_ui::bin_ui::features::chat::send_message::wire_send(&h.w, &h.client);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A draft".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_is_replying(true);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender(uuid::Uuid::new_v4().to_string().into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_timestamp("1700000000000".into());
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(h.b));
    h.stage("b.png");
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .invoke_send("A draft".into())
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "A draft"
    );
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    assert_eq!(h.staged(), ["b.png"]);
    assert!(h.w.get_toast_visible());
}

#[test]
fn queued_draft_navigation_uses_actual_owner_and_expires_on_session_reset() {
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A draft".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_is_replying(true);
    h.stage("a.png");
    let revision = h.client.chat_snapshot().attachment_revision;
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(h.b));
    let c = chatter_core::domain::ids::ChannelId::new();
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(c));
    // The B callback never ran. Its replacement must park what is actually
    // displayed under A, not the asynchronously expected intermediate B.
    chatter_ui::bin_ui::features::composer::sync_composer_draft(&h.w, &h.client, revision);
    assert_eq!(h.client.composer_owner_key(), c.to_string());
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty()
    );
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "A draft"
    );
    assert_eq!(h.staged(), ["a.png"]);
    h.client.clear_composer_session();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("new account draft".into());
    chatter_ui::bin_ui::features::composer::sync_composer_draft(&h.w, &h.client, revision);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "new account draft"
    );
    assert!(h.client.composer_owner_key().is_empty());
}

#[test]
fn definite_send_failure_parks_exact_reply_and_files_without_overwriting_new_input() {
    use slint::ComponentHandle;
    let h = GifHarness::new();
    let bytes = vec![25u8, 50, 75, 255, 100, 125, 150, 255];
    let author = uuid::Uuid::new_v4().to_string();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("failed caption".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_is_replying(true);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender(author.clone().into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_timestamp("1700000000000".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender_name("Author".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_preview("Photo".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_thumbnail(slint::Image::from_rgba8(slint::SharedPixelBuffer::<
            slint::Rgba8Pixel,
        >::clone_from_slice(
            &bytes, 2, 1
        )));
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_has_thumbnail(true);
    h.stage("missing.png");
    let send =
        chatter_ui::bin_ui::features::chat::send_message::take_composer_send(&h.w, &h.client)
            .unwrap();
    // The synthetic staged file does not exist: the production attachment
    // preparation fails before any deposit or network submission.
    assert!(
        !test_rt().block_on(chatter_ui::bin_ui::features::chat::send_message::deliver(
            h.w.as_weak(),
            h.client.clone(),
            send.clone(),
            std::time::Instant::now(),
        ))
    );
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("newer draft".into());
    chatter_ui::bin_ui::features::chat::send_message::recover_failed_send(&h.w, &h.client, send);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "newer draft"
    );
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    assert!(h.staged().is_empty());
    h.open(h.b);
    assert!(h.staged().is_empty());
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "newer draft"
    );
    // Clearing the newer draft makes room: re-entering the conversation
    // takes the parked send through the production path, where core moves
    // its files into the tray durably (dc3ee9d0) and the UI restores the rest.
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("".into());
    h.open(h.b);
    h.open(h.a);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "failed caption"
    );
    assert_eq!(h.staged(), ["missing.png"]);
    let reply = chatter_ui::bin_ui::features::chat::send_message::composer_reply(&h.w).unwrap();
    assert_eq!(reply.sender_id, author);
    assert_eq!(reply.timestamp, "1700000000000");
    assert_eq!(reply.sender_name, "Author");
    assert_eq!(reply.preview, "Photo");
    assert_eq!(reply.thumbnail, Some((bytes, 2, 1)));
}

#[test]
fn a_failed_gif_does_not_overwrite_a_new_uncommitted_word() {
    let (_tmp, client, w) = composer_with_caret("", 0);
    // Admit the frozen send before exercising the newer IME preedit guard.
    client.testing_set_logged_in(
        chatter_core::domain::ids::UserId::new(),
        1,
        "IME fixture".into(),
    );
    let channel = chatter_core::domain::ids::ChannelId::new();
    client.select_conversation(chatter_core::state::ActiveConversation::Channel(channel));
    chatter_ui::bin_ui::features::composer::switch_composer_draft(
        &w,
        &client,
        "",
        &channel.to_string(),
    );
    w.global::<chatter_ui::ChatPane>()
        .set_composer_text("old caption".into());
    let send = chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&w, &client).unwrap();
    ime(&w, "new", false);
    assert!(
        w.invoke_composer_has_preedit(),
        "precondition: the new word is still composing"
    );
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty()
    );
    chatter_ui::bin_ui::features::composer::gif::recover_gif_send(&w, &client, send);
    assert!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty(),
        "the old caption overwrote a composing word"
    );
    ime(&w, "new", true);
    assert_eq!(
        w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "new"
    );
    assert!(client.take_parked_send(false).is_none());
    assert_eq!(client.take_parked_send(true).unwrap().text, "old caption");
}

#[test]
fn a_gif_finishing_after_an_account_change_is_discarded() {
    // GifHarness is signed in as account A. Signing in again here would be
    // a second session, which strands the harness's composer before A sends.
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A's caption".into());
    let (tx, task) = h.pick();
    h.client.testing_set_logged_out();
    h.client
        .testing_set_logged_in(chatter_core::domain::ids::UserId::new(), 1, "B".into());
    // Bind B to the same channel before staging. The first draft swap of a
    // session clears the old account's trays, even when the channel is unchanged.
    h.open(h.a);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("B's draft".into());
    h.stage("b.png");
    assert_eq!(h.staged(), ["b.png"]);
    tx.send(Ok(gif_attachment())).unwrap();
    assert!(
        test_rt().block_on(task).unwrap().is_none(),
        "A's send survived into B's session"
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "B's draft"
    );
    assert_eq!(h.staged(), ["b.png"]);
    h.client.clear_pending_attachments();
    assert!(h.client.take_parked_send(true).is_none());
}

#[test]
fn sign_out_invalidates_recovery_before_resetting_the_visible_composer() {
    // GifHarness is signed in as account A. Signing in again here would be
    // a second session, which strands the harness's composer before A sends.
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A's caption".into());
    let old = chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).unwrap();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A's later draft".into());
    h.stage("private.png");
    chatter_ui::bin_ui::features::composer::reset_session(&h.w, &h.client);
    assert!(!h.client.composer_session_is_current(old.session_revision));
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty()
    );
    assert!(h.staged().is_empty());
    // A completion queued behind the reset must not repopulate the old UI.
    chatter_ui::bin_ui::features::composer::gif::recover_gif_send(&h.w, &h.client, old);
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty()
    );
    h.client.testing_set_logged_out();
    h.client
        .testing_set_logged_in(chatter_core::domain::ids::UserId::new(), 1, "B".into());
    h.client
        .select_conversation(chatter_core::state::ActiveConversation::Channel(h.a));
    chatter_ui::bin_ui::features::composer::switch_composer_draft(
        &h.w,
        &h.client,
        "",
        &h.a.to_string(),
    );
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .is_empty(),
        "A's draft restored under B"
    );
    assert!(h.client.take_parked_send(true).is_none());
}

#[test]
fn a_gif_upload_error_after_account_change_cannot_restore_or_show_a_toast() {
    // GifHarness is signed in as account A. Signing in again here would be
    // a second session, which strands the harness's composer before A sends.
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A's caption".into());
    let (tx, task) = h.pick();
    h.client.testing_set_logged_out();
    h.client
        .testing_set_logged_in(chatter_core::domain::ids::UserId::new(), 1, "B".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("B's draft".into());
    tx.send(Err("download failed".into())).unwrap();
    let expired = test_rt().block_on(task).unwrap().unwrap();
    chatter_ui::bin_ui::features::composer::gif::recover_gif_send(&h.w, &h.client, expired);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "B's draft"
    );
    assert!(
        !h.w.get_toast_visible(),
        "old-session failure appeared in B's UI"
    );
    assert!(h.client.take_parked_send(true).is_none());
}

#[test]
fn attachment_trays_follow_their_conversations_and_keep_captions() {
    use slint::Model;
    let h = GifHarness::new();
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("A caption".into());
    h.stage("a.png");
    h.open(h.b);
    assert!(h.staged().is_empty());
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_pending_attachments()
            .row_count(),
        0
    );
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("B caption".into());
    h.stage("b.png");
    h.open(h.a);
    assert_eq!(h.staged(), ["a.png"]);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_pending_attachments()
            .row_count(),
        1
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "A caption"
    );
    let send =
        chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).unwrap();
    assert_eq!(send.attachments[0].filename, "a.png");
    h.open(h.b);
    assert_eq!(h.staged(), ["b.png"]);
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_text()
            .as_str(),
        "B caption"
    );
}

#[test]
fn failed_reply_restores_its_thumbnail_after_navigation() {
    let h = GifHarness::new();
    let bytes = vec![25u8, 50, 75, 255, 100, 125, 150, 255];
    let image = slint::Image::from_rgba8(
        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&bytes, 2, 1),
    );
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_text("reply caption".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_is_replying(true);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender(uuid::Uuid::new_v4().to_string().into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_timestamp("1700000000000".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_to_sender_name("Author".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_preview("Photo".into());
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_thumbnail(image);
    h.w.global::<chatter_ui::ChatPane>()
        .set_composer_reply_has_thumbnail(true);
    let send =
        chatter_ui::bin_ui::features::composer::gif::begin_gif_send(&h.w, &h.client).unwrap();
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_reply_has_thumbnail()
    );
    h.open(h.b);
    chatter_ui::bin_ui::features::composer::gif::recover_gif_send(&h.w, &h.client, send);
    assert!(
        !h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    h.open(h.a);
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_is_replying()
    );
    assert!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_reply_has_thumbnail()
    );
    let restored =
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_reply_thumbnail()
            .to_rgba8()
            .unwrap();
    assert_eq!((restored.width(), restored.height()), (2, 1));
    assert_eq!(restored.as_bytes(), bytes.as_slice());
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_reply_to_sender_name()
            .as_str(),
        "Author"
    );
    assert_eq!(
        h.w.global::<chatter_ui::ChatPane>()
            .get_composer_reply_preview()
            .as_str(),
        "Photo"
    );
}

/// The Android reaction callback carries author/clock strings from production
/// conversion; exercise that boundary with a clock above f64's exact range.
#[test]
fn reaction_converter_callback_preserves_author_and_nanosecond_clock() {
    use chatter_core::domain::{
        UserId,
        ids::ChannelId,
        message::{ConversationType, Message},
    };
    use chatter_core::testing::inbox::{
        events::InboxEvent, polling::device::dispatch_control_content,
    };
    use std::sync::{Arc, Mutex};
    testing::init_no_event_loop();
    let window = MainWindow::new().unwrap();
    let channel = ChannelId::new();
    let author = UserId::new();
    let actor = UserId::new();
    let clock = 1_791_275_453_330_123_457u64;
    let message = Message::new_text(
        channel,
        ConversationType::Channel,
        Some(author),
        "synthetic".into(),
        clock,
    );
    let row = chatter_ui::bin_ui::converters::MessageDisplayData::from(
        chatter_core::ui::message_row::message_to_row(&message, "synthetic", &[], None),
    )
    .to_slint_with_user(&actor.to_string());
    let captured = Arc::new(Mutex::new(None));
    let capture = captured.clone();
    window
        .global::<chatter_ui::ChatPane>()
        .on_reaction_selected(move |sender, timestamp, _id, emoji| {
            let parsed_author: UserId = sender.as_str().parse().unwrap();
            let parsed_clock: u64 = timestamp.as_str().parse().unwrap();
            *capture.lock().unwrap() = Some(
                chatter_core::testing::services::gateway::builders::build_reaction_content_with_channel(
                    emoji.as_str(),
                    false,
                    &parsed_author.to_string(),
                    parsed_clock,
                    Some(&channel.to_string()),
                )
                .content
                .unwrap(),
            );
        });
    window
        .global::<chatter_ui::ChatPane>()
        .invoke_reaction_selected(row.sender_id, row.timestamp_ns, row.message_id, "👍".into());
    let (tx, mut rx) = tokio::sync::broadcast::channel(4);
    let stats = Arc::new(Default::default());
    dispatch_control_content(
        captured.lock().unwrap().take().unwrap(),
        &actor,
        1,
        "synthetic",
        clock + 1,
        &tx,
        &stats,
    );
    match rx.try_recv().unwrap() {
        InboxEvent::ChannelReaction {
            channel_id,
            sender_id,
            target_author_aci,
            target_sent_timestamp,
            ..
        } => {
            assert_eq!(channel_id, channel);
            assert_eq!(sender_id, actor);
            assert_eq!(target_author_aci, author.to_string());
            assert_eq!(target_sent_timestamp, clock);
        }
        _ => panic!("reaction did not reach channel dispatcher"),
    }
}

// Compile the production JNI-independent publication bookkeeping on the host.
#[path = "../../../vendor/i-slint-backend-android-activity/text_input_publication.rs"]
mod text_input_publication;

#[test]
fn fullscreen_call_uses_entire_chat_panel() {
    let shell = include_str!("../../../ui/main_chat_shell.slint");
    let panel = shell
        .split_once("chat-panel-area := Rectangle {")
        .unwrap()
        .1;
    for binding in [
        "framed: !root.compact-layout && !CallView.active-call-fullscreen;",
        ": !self.framed ? 0px",
        "y: 0px;",
        "width: self.framed ? parent.width - self.x : parent.width;",
        "height: parent.height;",
        "border-radius: 0px;",
        "border-width: 0px;",
        "thread-inset: self.framed ? Spacing.panel-gutter : 0px;",
        "show-thread: ChatPane.thread-panel-visible && !CallView.active-call-fullscreen;",
        "visible: chat-panel-area.show-thread;",
    ] {
        assert!(panel.contains(binding), "missing panel binding {binding}");
    }
    assert!(
        !panel.contains("border-width: self.framed")
            && !panel.contains("border-width: chat-panel-area.thread-docked"),
        "conversation column must remain borderless on the open canvas"
    );

    let header = include_str!("../../../ui/sidebar/sidebar_header.slint");
    assert!(
        !header.contains("DesktopChrome.macos"),
        "sidebar `< · >` navigation must render on all desktop platforms, not only macOS"
    );
    for token in [
        "if root.desktop-nav: HorizontalLayout {",
        "Icons.chevron-left",
        "Icons.chevron-right",
        "root.navigate-back()",
        "root.toggle-nav-history()",
        "root.navigate-forward()",
    ] {
        assert!(
            header.contains(token),
            "missing sidebar nav button token {token}"
        );
    }
}

/// Review regressions in the sidebar cards, pinned at the source text that
/// carries them (the behaviour is Slint-only layout and gesture arbitration).
#[test]
fn sidebar_card_touch_unread_and_rail_scroll_wiring_holds() {
    let strip = include_str!("../../../ui/sidebar/pinned_strip.slint");
    for line in [
        "immediate-child-press: root.touch;",
        "drag-axis-lock: root.touch;",
    ] {
        assert!(strip.contains(line), "every pinned strip needs `{line}`");
    }
    let chats = include_str!("../../../ui/sidebar/chats_card.slint");
    assert!(
        chats.contains("if root.card.collapsed && root.card.unread > 0")
            && chats.contains("SectionUnreadBadge { count: root.card.unread; }"),
        "a collapsed Chats card must show its aggregate unread count"
    );
    let sidebar = include_str!("../../../ui/sidebar/sidebar.slint");
    let start = sidebar
        .find("changed total-pending-requests")
        .expect("requests handler");
    let handler = &sidebar[start..];
    let handler = &handler[..handler
        .find("requests-row-was-visible = now-visible")
        .expect("handler end")];
    assert!(
        handler.contains("!root.desktop-rail"),
        "the desktop rail has no Requests row, so it must not compensate the scroll"
    );
}
