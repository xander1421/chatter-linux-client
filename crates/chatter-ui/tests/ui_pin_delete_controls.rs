//! RC82: one selection trash action, scope eligibility and explicit confirmation.
use chatter_ui::{
    Appearance, ConversationKind, MainWindow, MessageMenuActions, PinnedItem, SelectionChrome,
};
use i_slint_backend_testing as testing;
use slint::{
    ComponentHandle, ModelRc, VecModel,
    platform::{PointerEventButton, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

fn settle(w: &MainWindow) {
    w.window().set_size(slint::LogicalSize::new(412.0, 891.0));
    w.show().unwrap();
    // Past the slowest transition at the default 1x animation speed
    // (motion-emphasized 480ms since 15919403; 50ms covered it at 4x).
    slint::Timer::single_shot(std::time::Duration::from_millis(550), || {
        slint::quit_event_loop().unwrap()
    });
    slint::run_event_loop().unwrap();
}
fn visible(w: &MainWindow, label: &str) -> Option<testing::ElementHandle> {
    testing::ElementHandle::find_by_accessible_label(w, label)
        .find(|e| e.size().width > 0.0 && e.size().height > 0.0)
}
/// `label`'s element once it is on screen and has stopped moving. Sheets and
/// the phone chat pane slide in at the 1x default speed (15919403; the pane
/// from a one-frame timer, 3cf2b504) and are not instantiated while
/// offscreen; under this system-time backend a debug build renders far fewer
/// frames than the animation has, so one fixed settle is not always enough.
fn settled(w: &MainWindow, label: &str) -> testing::ElementHandle {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut last = None;
    loop {
        let now = visible(w, label).map(|e| (e.absolute_position(), e.size()));
        if now.is_some() && now == last {
            return visible(w, label).unwrap();
        }
        assert!(std::time::Instant::now() < deadline, "missing {label}");
        last = now;
        slint::Timer::single_shot(std::time::Duration::from_millis(50), || {
            slint::quit_event_loop().unwrap()
        });
        slint::run_event_loop().unwrap();
    }
}
fn click(w: &MainWindow, label: &str) {
    let e = settled(w, label);
    let p = e.absolute_position();
    let s = e.size();
    let position = slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    let button = PointerEventButton::Left;
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    settle(w);
}
#[test]
fn selection_scope_requires_eligibility_and_confirmation_in_both_themes() {
    assert!(chatter_ui::SLINT_DEBUG_INFO_ENABLED);
    testing::init_integration_test_with_system_time();
    let w = MainWindow::new().unwrap();
    // Signed out, the floating mesh-only strip (main_status_notices.slint)
    // covers the phone header where the selection bar's trash sits.
    w.global::<chatter_ui::AuthFlow>().set_is_signed_in(true);
    w.set_current_view("main".into());
    // The view handoff's window-sized tap blocker (app_view_transition.slint)
    // lasts motion-standard + 40ms; settle past it before the first tap.
    settle(&w);
    w.set_is_mobile_platform(true);
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::ChatPane>()
        .set_conversation_kind(ConversationKind::ServerDm);
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("Owned pin/delete fixture".into());
    let weak = w.as_weak();
    w.on_back_pressed(move || {
        if let Some(w) = weak.upgrade() {
            chatter_ui::bin_ui::features::back::handle_back(&w);
        }
    });
    let local = Rc::new(Cell::new(0));
    let both = Rc::new(Cell::new(0));
    let l = local.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_selection_delete_clicked(move || l.set(l.get() + 1));
    let b = both.clone();
    w.global::<SelectionChrome>()
        .on_delete_everyone(move || b.set(b.get() + 1));
    let thumbnail =
        slint::Image::from_rgb8(slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(120, 60));
    w.global::<chatter_ui::ChatPane>()
        .set_has_pinned_messages(true);
    w.global::<chatter_ui::ChatPane>()
        .set_pinned_thumbnail(thumbnail.clone());
    w.global::<chatter_ui::ChatPane>()
        .set_pinned_message_preview("A pinned landscape image".into());
    w.global::<chatter_ui::ChatPane>()
        .set_pinned_items(ModelRc::new(VecModel::from(vec![PinnedItem {
            message_id: "pin".into(),
            preview: "A long pinned message\nwith multiple lines\nto make a taller row".into(),
            sender_name: "You".into(),
            sent_time: "12:00".into(),
            thumbnail,
        }])));
    for dark in [false, true] {
        w.global::<Appearance>()
            .set_theme(if dark { "dark" } else { "light" }.into());
        w.global::<chatter_ui::ChatPane>().set_selection_mode(false);
        settle(&w);
        let bar = testing::ElementHandle::find_by_element_type_name(&w, "PinnedBar")
            .next()
            .unwrap();
        // The banner groups the thumbnail and text under one jump action.
        // Scope the image to that target so the list icon cannot satisfy it.
        let jump = visible(&w, "Go to pinned message: A pinned landscape image")
            .expect("pinned message jump target");
        assert_eq!(
            jump.accessible_role(),
            Some(testing::AccessibleRole::Button)
        );
        let left = jump.absolute_position().x;
        let right = left + jump.size().width;
        let images = bar
            .query_descendants()
            .match_type_name("Image")
            .match_predicate(move |element| {
                let x = element.absolute_position().x;
                x >= left && x + element.size().width <= right
            })
            .find_all();
        assert_eq!(images.len(), 1, "one image in the pinned banner");
        let image = &images[0];
        assert!(
            (image.absolute_position().y + image.size().height / 2.0
                - bar.absolute_position().y
                - bar.size().height / 2.0)
                .abs()
                < 1.0,
            "banner thumbnail must be vertically centered"
        );
        assert_eq!(image.size().width, 32.0);
        assert_eq!(image.size().height, 32.0);
        chatter_ui::bin_ui::features::back::push(&w, "pinned-messages");
        settle(&w);
        let images: Vec<_> =
            testing::ElementHandle::find_by_accessible_label(&w, "Pinned message image")
                .filter(|e| e.size().width > 0.0)
                .collect();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].size().width, 72.0);
        assert_eq!(images[0].size().height, 72.0);
        let row = visible(
            &w,
            "You: A long pinned message\nwith multiple lines\nto make a taller row",
        )
        .unwrap();
        assert!(
            (images[0].absolute_position().y + images[0].size().height / 2.0
                - row.absolute_position().y
                - row.size().height / 2.0)
                .abs()
                < 1.0,
            "rich pin thumbnail must be vertically centered"
        );
        chatter_ui::bin_ui::features::back::close(&w, "pinned-messages");
        settle(&w);
        for eligible in [false, true] {
            w.global::<chatter_ui::ChatPane>().set_selection_mode(true);
            w.global::<chatter_ui::ChatPane>()
                .set_selected_message_count(2);
            w.global::<SelectionChrome>()
                .set_can_delete_everyone(eligible);
            settle(&w);
            assert!(visible(&w, "Delete selected for everyone").is_none());
            assert!(visible(&w, "Delete selected for me").is_none());
            click(&w, "Delete selected");
            assert_eq!(visible(&w, "Delete for both").is_some(), eligible);
            // One scope is no choice: the dialog confirms it directly, with no
            // lone "Delete for me" chooser button (eec09335).
            assert_eq!(visible(&w, "Delete for me").is_some(), eligible);
            let old = (local.get(), both.get());
            click(&w, "Cancel");
            assert_eq!((local.get(), both.get()), old, "cancel must not delete");
            assert_eq!(
                w.global::<chatter_ui::ChatPane>()
                    .get_delete_confirm_count(),
                0
            );
            click(&w, "Delete selected");
            // Choosing a scope performs the delete in one tap (ac426115); the
            // single-scope confirm button reads "Delete" (eec09335).
            click(
                &w,
                if eligible {
                    "Delete for both"
                } else {
                    "Delete"
                },
            );
            assert_eq!(
                (local.get(), both.get()),
                if eligible {
                    (old.0, old.1 + 1)
                } else {
                    (old.0 + 1, old.1)
                }
            );
            assert_eq!(
                w.global::<chatter_ui::ChatPane>()
                    .get_delete_confirm_count(),
                0
            );
        }
    }
    w.global::<chatter_ui::ChatPane>().set_selection_mode(false);
    let single = Rc::new(Cell::new(0));
    let recorded = single.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_delete_message(move |_, _| recorded.set(recorded.get() + 1));
    for remote in [false, true] {
        let flags = w.global::<MessageMenuActions>();
        flags.set_delete_for_me(true);
        flags.set_delete_for_everyone(remote);
        w.global::<chatter_ui::ChatPane>()
            .set_context_menu_sender_id("author".into());
        w.global::<chatter_ui::ChatPane>()
            .set_context_menu_timestamp_ns("123".into());
        w.global::<chatter_ui::ChatPane>()
            .set_context_menu_visible(true);
        settle(&w);
        // One flat hold menu, no "More" drill-down (cc223345).
        click(&w, "Delete");
        assert_eq!(visible(&w, "Delete for both").is_some(), remote);
        assert!(chatter_ui::bin_ui::features::back::handle_back(&w));
        settle(&w);
        assert_eq!(
            w.global::<chatter_ui::ChatPane>()
                .get_delete_confirm_count(),
            0
        );
        assert_eq!(single.get(), 0, "Back cancels the scope choice");
    }

    // Every remote label must name the true destructive audience. Use real
    // pointer clicks through both stages and inspect the final target payload.
    let remote_target = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    let capture = remote_target.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_delete_everyone_message(move |author, stamp| {
            capture
                .borrow_mut()
                .push((author.to_string(), stamp.to_string()));
        });
    let local_target = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    let capture = local_target.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_delete_message(move |author, stamp| {
            capture
                .borrow_mut()
                .push((author.to_string(), stamp.to_string()));
        });
    for (kind, label) in [
        (ConversationKind::ServerDm, "Delete for both"),
        (ConversationKind::AnonDm, "Delete for both"),
        (ConversationKind::Channel, "Delete for everyone"),
        (ConversationKind::AnonGroup, "Delete for everyone"),
    ] {
        w.global::<chatter_ui::ChatPane>()
            .set_conversation_kind(kind);
        let flags = w.global::<MessageMenuActions>();
        flags.set_delete_for_me(true);
        flags.set_delete_for_everyone(true);
        for remote in [false, true] {
            w.global::<chatter_ui::ChatPane>()
                .set_context_menu_sender_id("exact-author".into());
            w.global::<chatter_ui::ChatPane>()
                .set_context_menu_timestamp_ns("987654321".into());
            w.global::<chatter_ui::ChatPane>()
                .set_context_menu_visible(true);
            settle(&w);
            click(&w, "Delete");
            assert!(visible(&w, label).is_some());
            let wrong = if label == "Delete for both" {
                "Delete for everyone"
            } else {
                "Delete for both"
            };
            assert!(visible(&w, wrong).is_none());
            let before = (remote_target.borrow().len(), local_target.borrow().len());
            let choice = if remote { label } else { "Delete for me" };
            // Choosing a scope performs the delete in one tap (ac426115).
            click(&w, choice);
            let target = if remote {
                remote_target.borrow()
            } else {
                local_target.borrow()
            };
            assert_eq!(
                target.last(),
                Some(&("exact-author".into(), "987654321".into()))
            );
            assert_eq!(
                (remote_target.borrow().len(), local_target.borrow().len()),
                if remote {
                    (before.0 + 1, before.1)
                } else {
                    (before.0, before.1 + 1)
                }
            );
        }
        // Actual Escape dispatch must dismiss either stage without deletion.
        // The stages are the scope chooser and, with one scope, its direct
        // confirm (eec09335); a chosen scope already deleted (ac426115).
        for confirm in [false, true] {
            w.global::<MessageMenuActions>()
                .set_delete_for_everyone(!confirm);
            w.global::<chatter_ui::ChatPane>()
                .set_context_menu_visible(true);
            settle(&w);
            click(&w, "Delete");
            assert_eq!(visible(&w, label).is_some(), !confirm);
            let before = (remote_target.borrow().len(), local_target.borrow().len());
            let text: slint::SharedString = slint::platform::Key::Escape.into();
            w.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            w.window().dispatch_event(WindowEvent::KeyReleased { text });
            settle(&w);
            assert_eq!(
                w.global::<chatter_ui::ChatPane>()
                    .get_delete_confirm_count(),
                0,
                "Escape cancels either delete stage"
            );
            assert_eq!(
                (remote_target.borrow().len(), local_target.borrow().len()),
                before
            );
        }
    }
    w.global::<chatter_ui::ChatPane>()
        .set_conversation_kind(ConversationKind::ServerDm);

    // The real wire must refuse a stale eligibility snapshot when a selected
    // row disappeared before confirmation, without deleting another subset.
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _entered = runtime.enter();
    let fixture = tempfile::tempdir().unwrap();
    // Off the real keyring: the marker must exist before the client opens.
    let db_path = chatter_core::system::Directories::with_base_dir(fixture.path().to_path_buf())
        .unwrap()
        .database_path();
    std::fs::write(
        db_path
            .parent()
            .unwrap()
            .join(chatter_core::system::keyring::NO_KEYRING_MARKER),
        b"",
    )
    .unwrap();
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(fixture.path().to_string_lossy().to_string())
        .build()
        .unwrap();
    chatter_ui::bin_ui::features::chat::wire(&w, &client);
    w.global::<chatter_ui::ChatPane>()
        .set_messages(ModelRc::new(VecModel::from(vec![
            chatter_ui::MessageItemData {
                message_id: "removed-call-message".into(),
                ..Default::default()
            },
        ])));
    w.global::<chatter_ui::ChatPane>()
        .invoke_message_selection_toggled("removed-call-message".into());
    w.global::<chatter_ui::ChatPane>()
        .set_messages(ModelRc::new(
            VecModel::<chatter_ui::MessageItemData>::default(),
        ));
    w.global::<SelectionChrome>().set_can_delete_everyone(true);
    let sent = Rc::new(Cell::new(0));
    let observed = sent.clone();
    w.global::<chatter_ui::ChatPane>()
        .on_delete_everyone_message(move |_, _| observed.set(observed.get() + 1));
    click(&w, "Delete selected");
    // One tap applies the scope (ac426115).
    click(&w, "Delete for both");
    assert_eq!(sent.get(), 0);
    assert!(!w.global::<SelectionChrome>().get_can_delete_everyone());
    assert!(
        w.global::<chatter_ui::ChatPane>().get_selection_mode(),
        "rejected deletion keeps the selection"
    );
    // A vanished row is reported as such (650b5754), before any scope check.
    assert!(w.get_toast_message().contains("no longer available"));
}
