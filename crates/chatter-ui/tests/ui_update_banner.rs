//! The signed updater's notice belongs to the Chats home screen.
use chatter_ui::{ChatPane, MainWindow, SearchPane, SidebarPane, UpdateGlobal};
use i_slint_backend_testing::{self as testing, ElementHandle};
use slint::ComponentHandle;

fn pump(window: &MainWindow) {
    slint::Timer::single_shot(std::time::Duration::from_millis(30), || {
        slint::quit_event_loop().unwrap();
    });
    window.run().unwrap();
}

fn visible(window: &MainWindow, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(window, label)
        .any(|element| element.size().width > 0.0 && element.size().height > 0.0)
}

fn bounds(window: &MainWindow, label: &str) -> (f32, f32) {
    let element = ElementHandle::find_by_accessible_label(window, label)
        .next()
        .unwrap_or_else(|| panic!("{label} is absent"));
    (element.absolute_position().y, element.size().height)
}

#[test]
fn update_banner_changes_action_across_download_and_restart() {
    testing::init_integration_test_with_system_time();
    let window = MainWindow::new().unwrap();
    window.set_current_view("main".into());
    window
        .window()
        .set_size(slint::LogicalSize::new(1100.0, 800.0));
    window.show().unwrap();
    let update = window.global::<UpdateGlobal>();
    update.set_version("0.1.0-rc122".into());
    update.set_state("available".into());
    pump(&window);
    assert!(visible(&window, "Update available"));
    assert!(visible(&window, "Update"));

    let chat = window.global::<ChatPane>();
    chat.set_channel_name("Desktop DM".into());
    pump(&window);
    assert!(!visible(&window, "App update"));
    chat.set_channel_name("".into());

    update.set_state("downloading".into());
    update.set_progress("Downloading and verifying…".into());
    pump(&window);
    assert!(visible(&window, "Downloading and verifying…"));

    update.set_state("ready".into());
    pump(&window);
    assert!(visible(&window, "Ready to restart"));
    assert!(visible(&window, "Restart"));

    update.set_state("available".into());
    update.set_play_distribution(true);
    pump(&window);
    assert!(visible(&window, "Update in Play Store"));

    update.set_state("error".into());
    update.set_error("Invalid update signature".into());
    pump(&window);
    assert!(visible(&window, "Update failed"));
    assert!(visible(&window, "Retry"));

    // The phone dock sits at the foot of a 740px window. Both the update
    // heading and its action must remain above it in every updater state.
    window.set_is_mobile_platform(true);
    window
        .window()
        .set_size(slint::LogicalSize::new(360.0, 740.0));
    pump(&window);
    for label in ["Update failed", "Retry", "Dismiss update"] {
        let (top, height) = bounds(&window, label);
        assert!(
            top >= 0.0 && top + height < 676.0,
            "{label} behind the dock: {top}+{height}"
        );
    }
    let sidebar = window.global::<SidebarPane>();
    chat.set_channel_name("Phone DM".into());
    sidebar.set_mobile_show_chat(true);
    pump(&window);
    assert!(!visible(&window, "App update"));
    sidebar.set_mobile_show_chat(false);
    pump(&window);
    assert!(visible(&window, "Dismiss update"));
    for tab in ["profile", "calls", "contacts", "mesh"] {
        sidebar.set_active_tab(tab.into());
        pump(&window);
        assert!(!visible(&window, "App update"), "update on {tab}");
    }
    sidebar.set_active_tab("chats".into());
    window.global::<SearchPane>().set_unified_search_open(true);
    pump(&window);
    assert!(!visible(&window, "App update"));
    window.global::<SearchPane>().set_unified_search_open(false);
    pump(&window);
    ElementHandle::find_by_accessible_label(&window, "Dismiss update")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    pump(&window);
    assert!(!visible(&window, "App update"));
    assert_eq!(update.get_state().as_str(), "error");
    assert_eq!(update.get_error().as_str(), "Invalid update signature");
    sidebar.set_active_tab("profile".into());
    pump(&window);
    sidebar.set_active_tab("chats".into());
    pump(&window);
    assert!(!visible(&window, "App update"));

    // A new offer can be displayed after the user dismissed an error.
    update.set_version("0.1.0-rc123".into());
    update.set_state("available".into());
    update.set_play_distribution(false);
    pump(&window);
    for label in ["Update available", "Update"] {
        let (top, height) = bounds(&window, label);
        assert!(
            top >= 0.0 && top + height < 676.0,
            "{label} behind the dock: {top}+{height}"
        );
    }
}
