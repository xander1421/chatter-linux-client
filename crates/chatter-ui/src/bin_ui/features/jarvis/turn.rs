//! One Jarvis turn in the open chat: its placeholder, and its reply only if
//! the account and conversation it was asked in are still on screen.

use slint::{ComponentHandle, Model, Weak};

use chatter_core::client::{ChatterClient, JarvisRow, JarvisSessionOwner};
use std::sync::Arc;

use super::local_messages::{push_rows, remove_jarvis_thinking_placeholder};
use crate::MainWindow;
use crate::bin_ui::features::history_owner::HistoryOwner;

/// Where a turn was asked. Capture on the UI thread, before spawning.
#[derive(Clone)]
pub(crate) struct TurnOwner {
    pub(super) session: JarvisSessionOwner,
    view: HistoryOwner,
}

impl TurnOwner {
    /// `None` when signed out.
    pub(crate) fn capture(client: &ChatterClient) -> Option<Self> {
        let auth = client.auth_snapshot();
        Some(Self {
            session: JarvisSessionOwner {
                user_id: auth.current_user_id?,
                revision: auth.session_revision,
            },
            view: HistoryOwner::capture(client, client.active_conversation()),
        })
    }

    fn is_current(&self, client: &ChatterClient) -> bool {
        self.view.is_current() && client.jarvis_session_is_current(self.session)
    }
}

/// Show `rows` (the last one the thinking placeholder). `false` if the chat
/// they belong to is gone, in which case the turn must not run.
pub(super) async fn begin_turn(
    weak: &Weak<MainWindow>,
    client: &Arc<ChatterClient>,
    owner: &TurnOwner,
    rows: Vec<JarvisRow>,
) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (weak, client, owner) = (weak.clone(), client.clone(), owner.clone());
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade()
            && owner.is_current(&client)
        {
            push_rows(&w, None, rows);
            sync_thinking(&w, &client);
            let _ = tx.send(());
        }
    });
    rx.await.is_ok()
}

/// Replace the placeholder with `reply`. `record` runs only if the reply is
/// shown.
pub(super) fn finish_turn(
    weak: Weak<MainWindow>,
    client: Arc<ChatterClient>,
    owner: TurnOwner,
    thinking_id: String,
    reply: JarvisRow,
    record: impl FnOnce(&ChatterClient) + Send + 'static,
) {
    let _ = slint::invoke_from_event_loop(move || match weak.upgrade() {
        Some(w) => publish_reply(&w, &client, &owner, &thinking_id, reply, record),
        None => client.jarvis_state().set_thinking(false),
    });
}

fn publish_reply(
    w: &MainWindow,
    client: &ChatterClient,
    owner: &TurnOwner,
    thinking_id: &str,
    reply: JarvisRow,
    record: impl FnOnce(&ChatterClient),
) {
    if owner.is_current(client) {
        record(client);
        push_rows(w, Some(thinking_id), vec![reply]);
    } else {
        remove_jarvis_thinking_placeholder(w, thinking_id);
    }
    sync_thinking(w, client);
}

/// Another turn may still be waiting in this chat.
fn sync_thinking(w: &MainWindow, client: &ChatterClient) {
    let thinking = w
        .global::<crate::ChatPane>()
        .get_messages()
        .iter()
        .any(|row| row.delivery_status.as_str() == "thinking");
    w.global::<crate::JarvisPane>()
        .set_jarvis_thinking(thinking);
    client.jarvis_state().set_thinking(thinking);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::domain::ids::{ChannelId, UserId};
    use chatter_core::state::ActiveConversation;

    fn test_client() -> (Arc<ChatterClient>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        // Off the real keyring: the marker must exist before the client opens.
        let db_path = chatter_core::system::Directories::with_base_dir(dir.path().to_path_buf())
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
        let client = ChatterClient::builder()
            .data_dir(dir.path().to_string_lossy().to_string())
            .build()
            .unwrap();
        (client, dir)
    }

    fn ids(w: &MainWindow) -> Vec<String> {
        w.global::<crate::ChatPane>()
            .get_messages()
            .iter()
            .map(|row| row.message_id.to_string())
            .collect()
    }

    #[test]
    fn a_reply_lands_only_in_the_chat_and_account_it_was_asked_in() {
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (client, _dir) = test_client();
        let w = MainWindow::new().unwrap();
        let pane = w.global::<crate::JarvisPane>();
        let chat = || ActiveConversation::Channel(ChannelId::new());
        let ask = || {
            let row = JarvisRow::thinking();
            let id = row.id.clone();
            push_rows(&w, None, vec![row]);
            sync_thinking(&w, &client);
            (TurnOwner::capture(&client).unwrap(), id)
        };
        let recorded = std::cell::Cell::new(0);
        let publish = |owner: &TurnOwner, id: &str| {
            let reply = JarvisRow::reply("private answer");
            let reply_id = reply.id.clone();
            publish_reply(&w, &client, owner, id, reply, |_| {
                recorded.set(recorded.get() + 1);
            });
            reply_id
        };

        assert!(TurnOwner::capture(&client).is_none(), "signed out");
        client.testing_set_logged_in(UserId::new(), 1, "Ana".into());
        client.select_conversation(chat());

        // Two turns waiting in one chat: the first reply leaves the second's
        // indicator on.
        let (owner, first) = ask();
        let (_, second) = ask();
        let reply = publish(&owner, &first);
        assert_eq!(ids(&w), [second.clone(), reply.clone()]);
        assert!(pane.get_jarvis_thinking());
        let last = publish(&owner, &second);
        assert_eq!(ids(&w), [reply.clone(), last.clone()]);
        assert!(!pane.get_jarvis_thinking());
        assert_eq!(recorded.get(), 2);

        // Moved to another chat, then to another account in the same chat.
        for switch_account in [false, true] {
            let before = ids(&w);
            let (owner, pending) = ask();
            if switch_account {
                client.testing_set_logged_in(UserId::new(), 1, "Bob".into());
            } else {
                client.select_conversation(chat());
            }
            publish(&owner, &pending);
            assert_eq!(ids(&w), before, "switch_account={switch_account}");
            assert!(!pane.get_jarvis_thinking());
            assert_eq!(recorded.get(), 2);
        }
    }
}
