//! The one conversion between core's `ConversationType` and the Slint
//! `ConversationKind` enum. Both matches are exhaustive, so a new core
//! variant fails to compile here instead of rendering as some other kind.

use chatter_core::domain::message::ConversationType;
use slint::ComponentHandle;

use crate::{ConversationKind, MainWindow};

pub fn conversation_kind(ct: &ConversationType) -> ConversationKind {
    match ct {
        ConversationType::Channel => ConversationKind::Channel,
        ConversationType::SavedMessages => ConversationKind::SavedMessages,
        ConversationType::ServerDm => ConversationKind::ServerDm,
        ConversationType::AnonDm => ConversationKind::AnonDm,
        ConversationType::AnonGroup => ConversationKind::AnonGroup,
        ConversationType::Mesh => ConversationKind::Mesh,
        ConversationType::MeshDm => ConversationKind::MeshDm,
    }
}

pub fn conversation_type(kind: ConversationKind) -> ConversationType {
    match kind {
        ConversationKind::Channel => ConversationType::Channel,
        ConversationKind::SavedMessages => ConversationType::SavedMessages,
        ConversationKind::ServerDm => ConversationType::ServerDm,
        ConversationKind::AnonDm => ConversationType::AnonDm,
        ConversationKind::AnonGroup => ConversationType::AnonGroup,
        ConversationKind::Mesh => ConversationType::Mesh,
        ConversationKind::MeshDm => ConversationType::MeshDm,
    }
}

/// Set the open conversation's kind on the header, thread panel and privacy
/// line, and whether core offers the GIF picker there. `private_channel`
/// only matters for a channel (invite-only). Clears
/// the privacy-line override, so a Jarvis statement never survives a switch
/// into another conversation; the Jarvis view sets it again after this.
pub fn set_conversation_kind(
    w: &MainWindow,
    ui_ctx: &chatter_core::client::ChatterClient,
    ct: &ConversationType,
    private_channel: bool,
) {
    let actions = ui_ctx.conversation_actions(ui_ctx.active_conversation());
    set_conversation_kind_with_actions(w, ui_ctx, ct, private_channel, actions);
}

/// Same as [`set_conversation_kind`], using `actions` precomputed off the UI thread.
pub fn set_conversation_kind_with_actions(
    w: &MainWindow,
    ui_ctx: &chatter_core::client::ChatterClient,
    ct: &ConversationType,
    private_channel: bool,
    actions: chatter_core::client::ConversationActions,
) {
    w.global::<crate::ChatPane>()
        .set_conversation_kind(conversation_kind(ct));
    w.global::<crate::ChatPane>()
        .set_can_thread(ct.can_thread());
    w.global::<crate::ChatPane>()
        .set_plain_delete_confirmation(ct.uses_plain_delete_confirmation());
    w.global::<crate::ChatPane>()
        .set_can_set_disappearing_from_menu(ct.can_set_disappearing_from_menu());
    w.global::<crate::ChatPane>()
        .set_private_channel(private_channel);
    w.global::<crate::ChatPane>()
        .set_composer_gifs_available(ct.gif_picker_available() && ui_ctx.gif_picker_available());
    w.global::<crate::ChatPane>()
        .set_header_can_call(actions.can_call);
    w.global::<crate::ChatPane>()
        .set_header_can_invite(actions.can_invite);
    w.global::<crate::ChatPane>()
        .set_header_can_open_settings(actions.can_open_settings);
    w.global::<crate::ChatPane>()
        .set_header_can_open_pinned_list(actions.can_open_pinned_list);
    w.global::<crate::ChatPane>()
        .set_privacy_line_override(Default::default());
    w.global::<crate::ChatPane>()
        .set_privacy_line_exposed(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_conversation_type_round_trips() {
        for ct in [
            ConversationType::Channel,
            ConversationType::SavedMessages,
            ConversationType::ServerDm,
            ConversationType::AnonDm,
            ConversationType::AnonGroup,
            ConversationType::Mesh,
            ConversationType::MeshDm,
        ] {
            assert_eq!(conversation_type(conversation_kind(&ct)), ct);
        }
    }
}
