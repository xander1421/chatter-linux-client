//! Chat action callbacks.
//!
//! Handles message interactions (reply, react, thread, more, view attachment).
//!
//! This module is organized into:
//! - `timers` - Audio/video progress timers
//! - `code_preview` - Code file preview with syntax highlighting
//! - `pdf_preview` - PDF file preview
//! - `video_player` - Video playback controls
//! - `message_actions` - Message click, reply, react, thread callbacks
//! - `attachment_view` - Main attachment viewing handler
//! - `audio_seek` - Audio seek callback
//! - `mini_player` - Audio controls outside the playing conversation
//! - `transfer_status` - Download/upload progress updates

use std::sync::Arc;

use crate::MainWindow;
use chatter_core::client::ChatterClient;

mod attachment_view;
mod audio_seek;
mod code_preview;
mod links;
pub(crate) mod media_viewer;
mod message_actions;
mod mini_player;
mod pdf_preview;
mod timers;
mod transfer_status;
pub(crate) use transfer_status::update_attachment_upload_state;
mod video_player;
mod viewer_image_cache;

/// These overlays can outlive the chat screen. Clear them on session end
/// without reloading the previous conversation's media.
pub fn close_media_overlays(window: &MainWindow) {
    use slint::ComponentHandle;
    media_viewer::clear_session();
    let pane = window.global::<crate::ChatPane>();
    pane.set_image_viewer_visible(false);
    pane.set_image_viewer_source(slint::Image::default());
    pane.set_image_viewer_filename("".into());
    pane.set_image_viewer_size("".into());
    pane.set_image_viewer_datetime("".into());
    pane.set_image_viewer_sender("".into());
    pane.set_image_viewer_caption("".into());
    pane.set_media_viewer_attachment_id("".into());
    pane.set_media_viewer_previous_thumbnail(slint::Image::default());
    pane.set_media_viewer_next_thumbnail(slint::Image::default());
    pane.set_media_viewer_position("".into());
    pane.set_media_viewer_has_previous(false);
    pane.set_media_viewer_has_next(false);
    pane.set_video_player_visible(false);
    pane.set_video_player_frame(slint::Image::default());
    pane.set_video_player_filename("".into());
    pane.set_video_player_is_playing(false);
    pane.set_video_player_progress(0.0);
    pane.set_video_player_elapsed("0:00".into());
    pane.set_video_player_duration("0:00".into());
    pane.set_code_preview_visible(false);
    pane.set_code_preview_plain_text("".into());
    pane.set_code_preview_filename("".into());
    pane.set_code_preview_language("".into());
    pane.set_code_preview_line_count(0);
    pane.set_pdf_preview_visible(false);
    pane.set_pdf_preview_image(slint::Image::default());
    pane.set_pdf_preview_filename("".into());
    pane.set_pdf_preview_error("".into());
    pane.set_pdf_preview_page_count(0);
    pane.set_pdf_preview_current_page(1);
    pane.set_pdf_preview_external_only(false);
    crate::bin_ui::gif_state::stop_gif_animation();
    crate::bin_ui::gif_state::clear_inline_gifs();
    crate::bin_ui::video_state::stop_video();
    timers::stop_video_progress_timer();
    mini_player::stop(window);
    crate::bin_ui::preview_state::clear_code_preview();
    pdf_preview::discard_content();
    viewer_image_cache::clear();
    crate::trim_allocator_memory();
}

/// Wire message action callbacks.
pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    links::wire(window, ui_ctx);
    media_viewer::wire(window, ui_ctx);
    message_actions::wire_message_clicked(window, ui_ctx);
    message_actions::wire_quote_clicked(window, ui_ctx);
    message_actions::wire_reply_clicked(window, ui_ctx);
    message_actions::wire_cancel_reply(window);
    message_actions::wire_react_clicked(window, ui_ctx);
    message_actions::wire_thread_clicked(window, ui_ctx);
    message_actions::wire_close_image_viewer(window, ui_ctx);
    attachment_view::wire_view_attachment(window, ui_ctx);
    audio_seek::wire_audio_seek(window);
    mini_player::wire(window, ui_ctx);
    code_preview::wire_code_preview_callbacks(window);
    pdf_preview::wire_pdf_preview_callbacks(window);
    video_player::wire_video_player_callbacks(window);
}
