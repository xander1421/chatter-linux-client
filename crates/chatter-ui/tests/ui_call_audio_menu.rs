//! In-call audio arrows: direct picker wiring and non-overlapping pointer targets.
use chatter_ui::MainWindow;
use i_slint_backend_testing as testing;
use slint::ComponentHandle;

fn pump_at(w: &MainWindow, width: f32, height: f32) {
    w.window().set_size(slint::LogicalSize::new(width, height));
    // Re-entering run() after quit returns immediately. Drive real frames and
    // wall-clock time so size/focus/height animations settle on every pump.
    for _ in 0..12 {
        w.window()
            .dispatch_event(slint::platform::WindowEvent::Resized {
                size: slint::LogicalSize::new(width, height),
            });
        slint::Timer::single_shot(std::time::Duration::from_millis(1), || {
            slint::quit_event_loop().unwrap();
        });
        w.run().unwrap();
        // ~550ms in all: longer than the slowest transition at the default
        // 1x animation speed (motion-emphasized 480ms since 15919403; the
        // device sheet's closing scrim otherwise still takes the next tap).
        std::thread::sleep(std::time::Duration::from_millis(45));
    }
}

fn click(w: &MainWindow, label: &str) {
    let element = testing::ElementHandle::find_by_accessible_label(w, label)
        .next()
        .unwrap();
    let pos = element.absolute_position();
    let size = element.size();
    let position = slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0);
    w.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    w.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
}

/// Exercise the real dock -> picker callbacks with pointer clicks.
/// No client or audio backend is created: callbacks stand in for enumeration.
/// The view handoff (app_view_transition.slint) holds a window-sized
/// stray-tap blocker for motion-standard + 40ms after `current-view` changes:
/// 360ms at the default animation speed since 15919403 (120ms before). Run
/// the loop past it once, as a user's first tap would come after it.
fn finish_view_handoff(w: &MainWindow) {
    slint::Timer::single_shot(std::time::Duration::from_millis(500), || {
        slint::quit_event_loop().unwrap();
    });
    w.run().unwrap();
}

#[test]
fn call_audio_arrows_are_independent_at_both_densities() {
    assert!(chatter_ui::SLINT_DEBUG_INFO_ENABLED);
    testing::init_integration_test_with_system_time();
    use chatter_ui::CallView;
    use std::{cell::Cell, rc::Rc};

    let w = MainWindow::new().unwrap();
    w.set_current_view("main".into());
    finish_view_handoff(&w);
    w.global::<chatter_ui::SidebarPane>()
        .set_mobile_show_chat(true);
    w.global::<chatter_ui::ChatPane>()
        .set_channel_name("Call test".into());
    let view = w.global::<CallView>();
    view.set_active_call_visible(true);
    let mut data = view.get_active_call_data();
    data.call_id = "audio-menu-test".into();
    data.title = "Call test".into();
    data.is_connected = true;
    view.set_active_call_data(data);
    let inputs = Rc::new(Cell::new(0));
    let outputs = Rc::new(Cell::new(0));
    for output in [false, true] {
        let weak = w.as_weak();
        let count = if output {
            outputs.clone()
        } else {
            inputs.clone()
        };
        let show = move || {
            count.set(count.get() + 1);
            let w = weak.upgrade().unwrap();
            let view = w.global::<CallView>();
            view.set_device_picker_type(
                if output || view.get_call_speaker_toggle() {
                    "audio_output"
                } else {
                    "audio"
                }
                .into(),
            );
            view.set_device_picker_visible(true);
        };
        if output {
            view.on_show_audio_output_picker(show);
        } else {
            view.on_show_audio_device_picker(show);
        }
    }
    let ends = Rc::new(Cell::new(0));
    {
        let count = ends.clone();
        let weak = w.as_weak();
        view.on_call_end(move || {
            count.set(count.get() + 1);
            weak.upgrade()
                .unwrap()
                .global::<CallView>()
                .set_active_call_visible(false);
        });
    }
    let mutes = Rc::new(Cell::new(0));
    let speakers = Rc::new(Cell::new(0));
    let routes = Rc::new(Cell::new(0));
    {
        let count = mutes.clone();
        let weak = w.as_weak();
        view.on_call_toggle_mute(move || {
            count.set(count.get() + 1);
            let w = weak.upgrade().unwrap();
            let view = w.global::<CallView>();
            view.set_call_is_muted(!view.get_call_is_muted());
        });
        let count = speakers.clone();
        view.on_call_toggle_speaker(move || count.set(count.get() + 1));
        let count = routes.clone();
        view.on_audio_device_selected(move |_| count.set(count.get() + 1));
        let count = routes.clone();
        view.on_audio_output_selected(move |_| count.set(count.get() + 1));
    }
    view.set_audio_devices(slint::ModelRc::new(slint::VecModel::from(vec![
        chatter_ui::AudioDeviceData {
            id: "input-1".into(),
            name: "Test microphone".into(),
            is_default: true,
        },
    ])));
    view.set_audio_output_devices(slint::ModelRc::new(slint::VecModel::from(vec![
        chatter_ui::AudioDeviceData {
            id: "output-1".into(),
            name: "Test output".into(),
            is_default: true,
        },
    ])));
    // Seven 48px targets and eight 8px gaps need 400px before stage gutters.
    // Narrow stages keep the two audio pairs together above camera/share/end.
    for (linked, width, stacked) in [
        (false, 1400.0, false),
        (false, 400.0, true),
        (false, 368.0, true),
        (false, 320.0, true),
        (true, 360.0, true),
        (true, 320.0, true),
    ] {
        w.set_is_mobile_platform(linked);
        view.set_call_speaker_toggle(linked);
        for fullscreen in [false, true] {
            view.set_active_call_fullscreen(fullscreen);
            for video in [false, true] {
                view.set_call_is_video_enabled(video);
                pump_at(&w, width, 800.0);
                if !linked && width < 368.0 {
                    assert!(
                        testing::ElementHandle::find_by_element_type_name(&w, "AppSidebarHost")
                            .next()
                            .is_none(),
                        "Covered sidebar must be unmounted"
                    );
                }
                let input_label = if linked {
                    "Select microphone, linked audio route"
                } else {
                    "Select microphone"
                };
                let output_label = if linked {
                    "Select output, linked audio route"
                } else {
                    "Select output"
                };
                let speaker_label = if linked {
                    "Toggle speaker"
                } else {
                    "Select audio output"
                };
                let mut boxes: Vec<(&str, f32, f32, f32, f32)> = Vec::new();
                for label in [
                    input_label,
                    "Mute microphone",
                    output_label,
                    speaker_label,
                    if video {
                        "Turn camera off"
                    } else {
                        "Turn camera on"
                    },
                    "Share screen",
                    "End call",
                ] {
                    let element = testing::ElementHandle::find_by_accessible_label(&w, label)
                        .next()
                        .unwrap_or_else(|| panic!("Missing {label}"));
                    let pos = element.absolute_position();
                    let size = element.size();
                    assert!(
                        size.width >= 48.0 && size.height >= 48.0,
                        "Small target {label}: {size:?}"
                    );
                    assert!(
                        pos.x >= 0.0
                            && pos.y >= 0.0
                            && pos.x + size.width <= width + 0.5
                            && pos.y + size.height <= 800.5,
                        "Offscreen {label}: {pos:?} {size:?}; linked={linked} width={width} fullscreen={fullscreen} video={video}"
                    );
                    if let Some(&(_, left, top, _, _)) = boxes.first() {
                        let i = boxes.len() as f32;
                        let (column, row) = if stacked && i >= 4.0 {
                            (i - 4.0 + 0.5, 1.0)
                        } else {
                            (i, 0.0)
                        };
                        assert!(
                            (pos.x - left - column * 56.0).abs() < 0.5
                                && (pos.y - top - row * 56.0).abs() < 0.5,
                            "Unexpected position for {label} at {pos:?}: width={width}, stacked={stacked}, fullscreen={fullscreen}, video={video}"
                        );
                    }
                    for (other, x, y, right, bottom) in &boxes {
                        assert!(
                            pos.x >= *right - 0.5
                                || pos.x + size.width <= *x + 0.5
                                || pos.y >= *bottom - 0.5
                                || pos.y + size.height <= *y + 0.5,
                            "Overlapping targets {label} and {other}"
                        );
                    }
                    boxes.push((label, pos.x, pos.y, pos.x + size.width, pos.y + size.height));
                }
                assert!(
                    testing::ElementHandle::find_by_accessible_label(&w, "Audio devices")
                        .next()
                        .is_none()
                );
                let mute_before = mutes.get();
                let input_before = inputs.get();
                let output_before = outputs.get();
                click(&w, "Mute microphone");
                assert_eq!(mutes.get(), mute_before + 1);
                assert_eq!((inputs.get(), outputs.get()), (input_before, output_before));
                assert!(!view.get_device_picker_visible());
                assert!(view.get_call_is_muted());
                click(&w, "Unmute microphone");
                assert_eq!(mutes.get(), mute_before + 2);
                assert!(!view.get_call_is_muted());
                assert_eq!((inputs.get(), outputs.get()), (input_before, output_before));
                for (label, output) in [(input_label, false), (output_label, true)] {
                    let speaker_before = speakers.get();
                    let before = if output { outputs.get() } else { inputs.get() };
                    click(&w, label);
                    pump_at(&w, width, 800.0);
                    // The arrow opens its picker directly; the combined
                    // audio-controls popover was removed (bc79c834).
                    assert!(view.get_device_picker_visible());
                    assert_eq!(
                        if output { outputs.get() } else { inputs.get() },
                        before + 1
                    );
                    assert_eq!(
                        view.get_device_picker_type().as_str(),
                        if output || linked {
                            "audio_output"
                        } else {
                            "audio"
                        }
                    );
                    let route_before = routes.get();
                    click(
                        &w,
                        if output || linked {
                            "Test output"
                        } else {
                            "Test microphone"
                        },
                    );
                    assert_eq!(routes.get(), route_before + 1);
                    assert_eq!(speakers.get(), speaker_before);
                    assert_eq!(ends.get(), 0);
                    assert!(!view.get_device_picker_visible());
                    assert_eq!(mutes.get(), mute_before + 2);
                    pump_at(&w, width, 800.0);
                }
                let speaker_before = speakers.get();
                let output_before = outputs.get();
                click(&w, speaker_label);
                if linked {
                    assert_eq!(speakers.get(), speaker_before + 1);
                    assert_eq!(outputs.get(), output_before);
                    assert!(!view.get_device_picker_visible());
                } else {
                    assert_eq!(speakers.get(), speaker_before);
                    assert_eq!(outputs.get(), output_before + 1);
                    assert!(view.get_device_picker_visible());
                    assert_eq!(view.get_device_picker_type().as_str(), "audio_output");
                    view.set_device_picker_visible(false);
                }
                pump_at(&w, width, 800.0);
                view.set_active_call_visible(false);
                pump_at(&w, width, 800.0);
                if !linked && !fullscreen && width < 368.0 {
                    assert!(
                        testing::ElementHandle::find_by_element_type_name(&w, "AppSidebarHost")
                            .next()
                            .is_some(),
                        "Sidebar must return when call hides"
                    );
                }
                view.set_active_call_visible(true);
                pump_at(&w, width, 800.0);
            }
        }
    }
    click(&w, "End call");
    pump_at(&w, 320.0, 800.0);
    assert_eq!(ends.get(), 1);
    assert!(!view.get_active_call_visible());
}
