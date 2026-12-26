//! Handle @Jarvis mentions in messages.
//!
//! Core decides whether a message is an @Jarvis request
//! (`ChatterClient::jarvis_mention`); this renders the turn and routes the
//! query to the JarvisService.

use std::sync::Arc;

use chatter_core::client::{ChatterClient, JarvisRow};
use chatter_core::domain::jarvis::JarvisContext;
use slint::Weak;

use super::turn::{TurnOwner, begin_turn, finish_turn};
use crate::MainWindow;

/// Handle a @Jarvis mention asynchronously.
///
/// Adds a thinking placeholder to the chat, asks Jarvis, and replaces the
/// placeholder with the response if `owner`'s chat is still open.
pub(crate) async fn handle_jarvis_mention(
    ui_ctx: &Arc<ChatterClient>,
    query: String,
    context: JarvisContext,
    owner: TurnOwner,
    weak_window: Weak<MainWindow>,
) {
    let thinking = JarvisRow::thinking();
    let thinking_id = thinking.id.clone();
    if !begin_turn(&weak_window, ui_ctx, &owner, vec![thinking]).await {
        return;
    }

    let result = ui_ctx
        .jarvis_ask_for_session(&context, &query, owner.session)
        .await;
    let response = result.unwrap_or_else(|e| {
        tracing::error!("Jarvis error: {}", e);
        chatter_i18n::trf("I encountered an error: {}", &[&e])
    });

    let reply = JarvisRow::inline_reply(&query, &response);
    finish_turn(
        weak_window,
        ui_ctx.clone(),
        owner,
        thinking_id,
        reply,
        move |client| {
            let state = client.jarvis_state();
            state.add_user_message(&query, Some(&context.context_id));
            state.add_assistant_message(&response);
        },
    );
}
