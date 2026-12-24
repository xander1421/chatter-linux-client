//! The real header route opens a screen before async reads and shows failures.
use chatter_core::{
    domain::{anon_group::AnonGroupId, ids::ChannelId},
    state::ActiveConversation,
};
use chatter_ui::{
    MainWindow,
    bin_ui::features::{back, chat::header_actions, modals},
};
use slint::ComponentHandle;

fn pump(w: &MainWindow) {
    for _ in 0..4 {
        slint::Timer::single_shot(std::time::Duration::from_millis(25), || {
            slint::quit_event_loop().unwrap();
        });
        w.run().unwrap();
    }
}

fn pump_until(w: &MainWindow, ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !ready() && std::time::Instant::now() < deadline {
        pump(w);
    }
    assert!(
        ready(),
        "background settings paint did not complete within 3 seconds"
    );
}

#[test]
fn settings_route_opens_immediately_reports_missing_rows_and_discards_late_paints() {
    assert!(
        chatter_ui::SLINT_DEBUG_INFO_ENABLED,
        "run with --features ui-test-debug"
    );
    // Set before building the client: no original database or OS keyring.
    unsafe {
        std::env::set_var("CHATTER_NO_KEYRING", "1");
        std::env::set_var(
            "CHATTER_DB_PASSPHRASE",
            "disposable-settings-route-passphrase",
        );
        std::env::set_var("CHATTER_HEADLESS", "1");
    }
    i_slint_backend_testing::init_integration_test_with_system_time();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let fixture = tempfile::tempdir().unwrap();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(fixture.path().to_string_lossy().into_owned())
        .build()
        .unwrap();
    let w = MainWindow::new().unwrap();
    w.window().set_size(slint::LogicalSize::new(360.0, 740.0));
    w.set_current_view("main".into());
    w.show().unwrap();
    header_actions::wire(&w, &client);

    // Stored invite-only channel: metadata must appear even when roster loading fails.
    let stored = ChannelId::new();
    let db_path = chatter_core::system::Directories::with_base_dir(fixture.path().to_path_buf())
        .unwrap()
        .database_path();
    let db = std::sync::Arc::new(
        chatter_core::testing::storage::Database::open(
            &db_path,
            "disposable-settings-route-passphrase",
        )
        .unwrap(),
    );
    let row = chatter_core::domain::channel::Channel::new(
        stored,
        "Invite-only fixture".into(),
        chatter_core::domain::ChannelType::Private,
        chatter_core::domain::ids::UserId::new(),
    );
    chatter_core::testing::storage::repositories::channel_repo::ChannelRepository::new(db)
        .insert(&row)
        .unwrap();
    client.select_conversation(ActiveConversation::Channel(stored));
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    assert_eq!(w.get_active_modal().as_str(), "channel-settings");
    pump_until(&w, || {
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    });
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_name()
            .as_str(),
        "Invite-only fixture"
    );
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_type()
            .as_str(),
        "private"
    );
    assert!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_error()
            .starts_with("Couldn't load members:")
    );
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    );

    // Owner on a 360x740 phone viewport: scrolling the overview ScrollView to
    // the bottom must bring the "Archive or delete" manage-row card fully into
    // view with its full touch target height (>= 48px).
    let host = w.global::<chatter_ui::ModalHostState>();
    host.set_channel_settings_is_owner(true);
    host.set_channel_settings_can_archive(true);
    host.set_channel_settings_can_delete(true);
    host.set_channel_settings_can_leave(false);
    pump(&w);
    // Scroll the ChannelSettings overview ScrollView all the way to the bottom.
    for _ in 0..8 {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(300.0, 400.0),
                delta_x: 0.0,
                delta_y: -200.0,
            });
    }
    pump(&w);
    let manage_hits: Vec<_> = i_slint_backend_testing::ElementHandle::find_by_accessible_label(
        &w,
        "Archive or delete",
    )
    .map(|e| (e.absolute_position(), e.size()))
    .collect();
    let scroll_bounds: Vec<_> =
        i_slint_backend_testing::ElementHandle::find_by_element_type_name(&w, "ScrollView")
            .map(|e| (e.absolute_position(), e.size()))
            .collect();
    let (manage_pos, manage_size) = manage_hits
        .iter()
        .copied()
        .max_by(|a, b| a.1.height.total_cmp(&b.1.height))
        .expect("Archive or delete row must exist in overview after scrolling");
    assert!(
        manage_size.height >= 48.0,
        "Archive or delete row must keep touch target height >= 48px on phone viewport, got {}",
        manage_size.height
    );
    let scroll_bottom = scroll_bounds
        .iter()
        .map(|(p, s)| p.y + s.height)
        .fold(0.0_f32, f32::max);
    assert!(
        manage_pos.y + manage_size.height <= scroll_bottom + 1.0,
        "Archive or delete row (y={}..{}) must fit inside ScrollView bottom ({scroll_bottom}) when scrolled to bottom",
        manage_pos.y,
        manage_pos.y + manage_size.height
    );

    back::close(&w, "channel-settings");

    let channel = ChannelId::new();
    client.select_conversation(ActiveConversation::Channel(channel));
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    assert_eq!(
        w.get_active_modal().as_str(),
        "channel-settings",
        "settings must open before background work"
    );
    assert!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    );
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_can_delete()
    );
    pump_until(&w, || {
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    });
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_error()
            .as_str(),
        "Channel not found"
    );
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    );
    assert_eq!(w.get_active_modal().as_str(), "channel-settings");

    assert!(
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(&w, "Channel not found")
            .any(|element| element.size().width > 0.0 && element.size().height > 0.0),
        "missing-channel error must have a rendered readable text element"
    );

    back::close(&w, "channel-settings");
    let group = AnonGroupId::new();
    client.select_conversation(ActiveConversation::AnonGroup(group));
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    assert_eq!(w.get_active_modal().as_str(), "channel-settings");
    pump_until(&w, || {
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    });
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_error()
            .as_str(),
        "Private group not found"
    );
    assert!(
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    );

    // Finishing a read must not move settings above a newer modal.
    back::close(&w, "channel-settings");
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    back::push(&w, "settings");
    pump(&w);
    assert_eq!(w.get_active_modal().as_str(), "settings");
    back::close(&w, "settings");

    // A dismissed screen must stay dismissed when its queued error arrives.
    back::close(&w, "channel-settings");
    client.select_conversation(ActiveConversation::Channel(channel));
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    back::close(&w, "channel-settings");
    w.global::<chatter_ui::ModalHostState>()
        .set_channel_settings_error("dismissed sentinel".into());
    pump(&w);
    assert_ne!(w.get_active_modal().as_str(), "channel-settings");
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_error()
            .as_str(),
        "dismissed sentinel"
    );

    // Nor may an old channel paint overwrite the new conversation's screen.
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    client.select_conversation(ActiveConversation::AnonGroup(group));
    w.global::<chatter_ui::ChatPane>()
        .invoke_chat_settings_clicked();
    pump_until(&w, || {
        !w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_loading()
    });
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_id()
            .as_str(),
        group.to_string()
    );
    assert_eq!(
        w.global::<chatter_ui::ModalHostState>()
            .get_channel_settings_error()
            .as_str(),
        "Private group not found"
    );

    back::close(&w, "channel-settings");
    let other = ChannelId::new();
    client.select_conversation(ActiveConversation::Channel(other));
    modals::open_channel_settings(w.as_weak(), client.clone(), channel);
    pump(&w);
    assert_ne!(
        w.get_active_modal().as_str(),
        "channel-settings",
        "a stale open must not open settings"
    );
}
