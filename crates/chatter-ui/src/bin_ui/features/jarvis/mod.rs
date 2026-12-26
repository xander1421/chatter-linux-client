//! Jarvis AI assistant UI features.
//!
//! The AI channel (a local virtual channel) is the single Jarvis surface;
//! @Jarvis mentions and slash commands in real channels are intercepted
//! pre-send and answered locally.

pub mod channel_view;
mod local_messages;
pub mod memory_view;
pub mod mention_handler;
mod turn;

pub(crate) use channel_view::handle_jarvis_channel_send;
pub use channel_view::{is_jarvis_channel_str, load_jarvis_channel_into_ui};
pub use chatter_core::client::JarvisCommand;
pub use chatter_core::ui::parse_slash_command;
pub use local_messages::{
    add_jarvis_thinking_placeholder, remove_jarvis_thinking_placeholder,
    replace_thinking_with_response,
};
pub(crate) use mention_handler::handle_jarvis_mention;
pub(crate) use turn::TurnOwner;
