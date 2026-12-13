//! Pure phone geometry regression; no client, database or credentials.
use chatter_ui::{ConversationKind, MainWindow, MessageItemData};
use i_slint_backend_testing as testing;
use slint::{ComponentHandle, ModelRc, VecModel};

fn pump(w: &MainWindow, millis: u64) {
    w.window().set_size(slint::LogicalSize::new(412.0, 891.0));
    slint::Timer::single_shot(std::time::Duration::from_millis(millis), || {
        slint::quit_event_loop().unwrap();
    });
    w.show().unwrap();
    slint::run_event_loop().unwrap();
}

fn visible(w: &MainWindow, label: &str) -> Vec<testing::ElementHandle> {
    testing::ElementHandle::find_by_accessible_label(w, label)
        .filter(|e| e.size().height > 0.0 && e.size().width > 0.0)
        .collect()
}

#[test]
fn call_metadata_is_below_status_beside_icon_with_channel_identity_only() {
    assert!(
        chatter_ui::SLINT_DEBUG_INFO_ENABLED,
        "requires ui-test-debug"
    );
    testing::init_integration_test_with_system_time();
    let w = MainWindow::new().unwrap();
    w.set_current_view("main".into());
    w.set_is_mobile_platform(true);
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("Call fixture".into());
    // Let the phone's chat push finish before checking horizontal bounds.
    pump(&w, 500);
    for kind in [ConversationKind::Channel, ConversationKind::ServerDm] {
        w.global::<chatter_ui::ChatPane>()
            .set_conversation_kind(kind);
        w.global::<chatter_ui::ChatPane>()
            .set_is_dm(kind == ConversationKind::ServerDm);
        for (own, continuation, show_sender) in [
            (false, false, true),
            (true, false, true),
            (false, true, true),
            (false, false, false),
        ] {
            for (status, duration) in [
                ("incoming", "1 min 30 s"),
                ("missed", ""),
                ("declined", ""),
                ("started", ""),
                ("ended", "1 min 30 s"),
            ] {
                if kind != ConversationKind::Channel && matches!(status, "started" | "ended") {
                    continue;
                }
                let row = MessageItemData {
                    message_id: "call-geometry".into(),
                    sender_id: "caller-fixture".into(),
                    sender_name: "Caller Fixture".into(),
                    sender_initials: "CF".into(),
                    timestamp: "17:42".into(),
                    is_call: true,
                    is_own: own,
                    is_continuation: continuation,
                    show_sender,
                    call_type: status.into(),
                    call_duration: duration.into(),
                    ..Default::default()
                };
                w.global::<chatter_ui::ChatPane>()
                    .set_messages(ModelRc::new(VecModel::from(vec![row])));
                pump(&w, 80);
                // MessageCall combines duration and clock in one caption.
                let caption = if duration.is_empty() {
                    "17:42".to_owned()
                } else {
                    format!("{duration} · 17:42")
                };
                let metadata = visible(&w, &caption);
                assert_eq!(metadata.len(), 1, "expected one call caption {caption:?}");
                let clock = &metadata[0];
                let label = match status {
                    "started" if own => "Outgoing call started",
                    "started" => "Incoming call started",
                    "ended" if own => "Outgoing call ended",
                    "ended" => "Incoming call ended",
                    "missed" => "Missed call",
                    "declined" => "Declined call",
                    _ if own => "Outgoing call",
                    _ => "Incoming call",
                };
                // Since 77816701 the bubble is the accessible button carrying
                // this label and the status Text is `accessible-role: none`,
                // out of the accessibility tree: find the status by its id,
                // and the label on the button that speaks it.
                assert!(
                    visible(&w, label)
                        .iter()
                        .any(|e| e.accessible_role() == Some(testing::AccessibleRole::Button)),
                    "the call card does not speak {label:?}"
                );
                let status_el =
                    testing::ElementHandle::find_by_element_id(&w, "MessageCall::call-status")
                        .find(|e| e.size().height > 0.0 && e.size().width > 0.0)
                        .expect("call status");
                let cp = clock.absolute_position();
                let sp = status_el.absolute_position();
                assert!(
                    cp.y >= sp.y + status_el.size().height - 0.5,
                    "call caption must sit below the status"
                );
                assert!(
                    cp.x + clock.size().width >= sp.x + status_el.size().width - 0.5,
                    "call caption must span the status column"
                );
                let icon = visible(&w, "Call icon")
                    .into_iter()
                    .next()
                    .expect("call icon");
                let ip = icon.absolute_position();
                assert!(
                    ip.x >= cp.x + clock.size().width - 0.5
                        && ip.x >= sp.x + status_el.size().width - 0.5
                        && ip.x + icon.size().width <= 412.5,
                    "call icon must fit to the right of both labels"
                );
                let text_center = (sp.y + cp.y + clock.size().height) / 2.0;
                assert!(
                    (ip.y + icon.size().height / 2.0 - text_center).abs() <= 1.0,
                    "call icon must center beside the status and caption"
                );
                let identity =
                    kind == ConversationKind::Channel && !own && !continuation && show_sender;
                // The avatar is a profile button named for its action since
                // 77816701 (it overrides Avatar's own "Avatar for CF").
                assert_eq!(
                    !visible(&w, "View profile of Caller Fixture").is_empty(),
                    identity,
                    "avatar: {kind:?}, own={own}, continuation={continuation}, show={show_sender}, status={status}"
                );
                assert_eq!(
                    !visible(&w, "Caller Fixture").is_empty(),
                    identity,
                    "name: {kind:?}, own={own}, continuation={continuation}, show={show_sender}, status={status}"
                );
                assert!(cp.x >= 0.0 && cp.x + clock.size().width <= 412.5);
            }
        }
    }
}
