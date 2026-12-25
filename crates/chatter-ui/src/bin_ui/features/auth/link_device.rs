//! Link-device callback wiring (new-device side).
//!
//! Pure UI plumbing: forwards user actions to `ChatterClient::link_device_*`
//! façade methods and renders [`LinkProgress`] events into widget state. All
//! orchestration, session state, polling, and error formatting stays in
//! `chatter-core`'s link-device service.

use std::sync::Arc;

use slint::ComponentHandle;

use chatter_core::client::ChatterClient;
use chatter_core::client::LinkProgress;

use super::initial_data::load_initial_data;
use crate::MainWindow;

pub fn wire_link_device(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    wire_start(window, ui_ctx);
    wire_cancel(window, ui_ctx);
    wire_copy(window);
}

fn wire_start(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ui_ctx = ui_ctx.clone();
    let weak = window.as_weak();

    window
        .global::<crate::AuthFlow>()
        .on_link_device_start(move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();

            if let Some(w) = weak.upgrade() {
                if w.global::<crate::AuthFlow>().get_link_device_active() {
                    return;
                }
                w.global::<crate::AuthFlow>().set_link_device_active(true);
                w.global::<crate::AuthFlow>()
                    .set_link_device_error("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_device_status(chatter_i18n::tr("Generating QR code…").into());
                w.global::<crate::AuthFlow>().set_link_device_url("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_device_qr(slint::Image::default());
            }

            crate::rt_handle().spawn(async move {
                let mut rx = match ui_ctx.link_device_run().await {
                    Ok(rx) => rx,
                    Err(e) => {
                        set_error(&weak, e.user_message());
                        return;
                    }
                };

                let mut verification_code = String::new();
                while let Some(event) = rx.recv().await {
                    match event {
                        LinkProgress::QrReady {
                            url,
                            qr_png,
                            verification_code: code,
                            ..
                        } => {
                            verification_code = code;
                            let pixels = decode_png_to_rgba(&qr_png);
                            let url_for_ui = url;
                            let weak_for_ui = weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak_for_ui.upgrade() {
                                    if let Some((px, ww, hh)) = pixels {
                                        w.global::<crate::AuthFlow>().set_link_device_qr(
                                            crate::bin_ui::slint_conversions::rgba_to_slint_image(
                                                &px, ww, hh,
                                            ),
                                        );
                                    }
                                    w.global::<crate::AuthFlow>()
                                        .set_link_device_url(url_for_ui.into());
                                }
                            });
                        }
                        LinkProgress::WaitingForApproval => {
                            set_status(
                                &weak,
                                &chatter_i18n::trf(
                                    "Verification code: {}\n\
                                 Check your other device shows the same code, then approve there.",
                                    &[&verification_code],
                                ),
                            );
                        }
                        LinkProgress::Approved => {
                            set_status(
                                &weak,
                                &chatter_i18n::tr("Approved! Setting up this device…"),
                            );
                        }
                        LinkProgress::Linked(_completed) => {
                            finish_linked(&weak, &ui_ctx).await;
                            return;
                        }
                        LinkProgress::Failed(msg) => {
                            set_error(&weak, msg);
                            return;
                        }
                        LinkProgress::Cancelled => {
                            set_status(
                                &weak,
                                &chatter_i18n::tr(
                                    "This QR code expired or was cancelled. Generate a new one.",
                                ),
                            );
                            let weak_for_view = weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak_for_view.upgrade() {
                                    w.global::<crate::AuthFlow>().set_link_device_active(false);
                                    w.global::<crate::AuthFlow>().set_link_device_url("".into());
                                    w.global::<crate::AuthFlow>()
                                        .set_link_device_qr(slint::Image::default());
                                }
                            });
                            return;
                        }
                    }
                }
            });
        });
}

fn wire_cancel(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ui_ctx = ui_ctx.clone();
    let weak = window.as_weak();

    window
        .global::<crate::AuthFlow>()
        .on_link_device_cancel(move || {
            let ui_ctx = ui_ctx.clone();
            crate::rt_handle().spawn(async move {
                let _ = ui_ctx.link_device_cancel().await;
            });

            if let Some(w) = weak.upgrade() {
                w.global::<crate::AuthFlow>().set_link_device_active(false);
                w.global::<crate::AuthFlow>().set_link_device_url("".into());
                w.global::<crate::AuthFlow>()
                    .set_link_device_qr(slint::Image::default());
                w.set_current_view("login".into());
            }
        });
}

fn wire_copy(window: &MainWindow) {
    let weak = window.as_weak();
    window
        .global::<crate::AuthFlow>()
        .on_link_device_copy(move || {
            let Some(w) = weak.upgrade() else { return };
            let url = w
                .global::<crate::AuthFlow>()
                .get_link_device_url()
                .to_string();
            if url.is_empty() {
                return;
            }

            #[cfg(any(
                target_os = "android",
                target_os = "ios",
                target_os = "macos",
                feature = "ui-test-debug"
            ))]
            {
                let copied = crate::platform::clipboard::set_text(
                    &chatter_i18n::tr("Device link"),
                    &url,
                    // Whoever opens this link can link their device to the account.
                    true,
                )
                .is_ok();
                show_copy_result(&w, &url, copied);
            }
            #[cfg(all(
                not(any(target_os = "android", target_os = "ios", target_os = "macos")),
                not(feature = "ui-test-debug")
            ))]
            {
                let weak = weak.clone();
                std::thread::spawn(move || {
                    // Retain the X11 clipboard owner after copying. The same native
                    // backend also supports macOS/Windows without wl-copy or xclip.
                    static CLIPBOARD: std::sync::Mutex<Option<arboard::Clipboard>> =
                        std::sync::Mutex::new(None);
                    let copied = (|| -> Result<(), String> {
                        let mut clipboard =
                            CLIPBOARD.lock().map_err(|_| "Clipboard unavailable")?;
                        if clipboard.is_none() {
                            *clipboard =
                                Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
                        }
                        clipboard
                            .as_mut()
                            .unwrap()
                            .set_text(url.clone())
                            .map_err(|e| e.to_string())
                    })()
                    .is_ok();
                    let _ = weak.upgrade_in_event_loop(move |w| show_copy_result(&w, &url, copied));
                });
            }
        });
}

fn show_copy_result(w: &MainWindow, url: &str, copied: bool) {
    // Copy feedback must not replace the verification code/progress, nor land
    // on a replacement QR page after a delayed clipboard operation completes.
    if w.get_current_view().as_str() != "link-device"
        || w.global::<crate::AuthFlow>().get_link_device_url().as_str() != url
    {
        return;
    }
    w.set_toast_message(
        if copied {
            chatter_i18n::tr("Link copied to clipboard.")
        } else {
            chatter_i18n::tr("Unable to copy link. Please try again.")
        }
        .into(),
    );
    w.set_toast_variant(if copied { "success" } else { "error" }.into());
    w.set_toast_visible(true);
}

// ============================================================================
// Helpers
// ============================================================================

fn set_status(weak: &slint::Weak<MainWindow>, msg: &str) {
    let weak = weak.clone();
    let msg = msg.to_string();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::AuthFlow>()
                .set_link_device_status(msg.into());
        }
    });
}

fn set_error(weak: &slint::Weak<MainWindow>, msg: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::AuthFlow>().set_link_device_active(false);
            w.global::<crate::AuthFlow>().set_link_device_url("".into());
            w.global::<crate::AuthFlow>()
                .set_link_device_qr(slint::Image::default());
            w.global::<crate::AuthFlow>()
                .set_link_device_error(msg.into());
        }
    });
}

fn decode_png_to_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(bytes).ok()?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Some((rgba.into_raw(), w, h))
}

/// Post-link bring-up. Mirrors the tail of password login: starts background
/// services on the SDK, subscribes to domain events, switches the view,
/// loads initial data and presence.
async fn finish_linked(weak: &slint::Weak<MainWindow>, ui_ctx: &Arc<ChatterClient>) {
    if let Err(e) = ui_ctx.start().await {
        set_error(
            weak,
            chatter_i18n::trf("post-link bring-up failed: {}", &[&e]),
        );
        return;
    }

    super::session_tasks::restart_session_event_subscribers(weak.clone(), ui_ctx, None);

    let weak_for_view = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak_for_view.upgrade() {
            w.global::<crate::AuthFlow>().set_link_device_active(false);
            w.global::<crate::AuthFlow>().set_is_signed_in(true);
            w.set_current_view("main".into());
        }
    });

    load_initial_data(weak.clone(), ui_ctx).await;
    ui_ctx.initialize_presence().await;
}
