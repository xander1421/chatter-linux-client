//! Context builder for the remote assistant: the owner's own remote
//! conversation history, nothing else.

use std::sync::Arc;

use crate::domain::UserId;
use crate::domain::jarvis::{JarvisContext, JarvisConversation, Role};

use crate::storage::repositories::JarvisMemoryRepository;

use super::error::JarvisError;

/// Most recent stored turns the builder reads as chat history.
pub(crate) const HISTORY_TURN_LIMIT: u32 = 60;

/// The broker rejects a request holding a longer turn (`ChatTurn.content`
/// max_len, in characters).
const MAX_TURN_CHARS: usize = 100_000;

/// Context builder for enriching Jarvis queries.
pub struct ContextBuilder {
    memory_repo: Arc<JarvisMemoryRepository>,
}

/// Built context for a Jarvis query.
#[derive(Debug, Default)]
pub struct BuiltContext {
    /// Recent conversation history.
    pub history: Vec<JarvisConversation>,
}

impl ContextBuilder {
    /// Create a new context builder.
    pub fn new(memory_repo: Arc<JarvisMemoryRepository>) -> Self {
        Self { memory_repo }
    }

    /// Remote context includes only this owner's new remote conversation.
    /// Legacy facts, entities, summaries and local history never enter the prompt.
    pub fn build_remote(
        &self,
        context: &JarvisContext,
        owner: &UserId,
    ) -> Result<BuiltContext, JarvisError> {
        let remote = context.for_remote(owner);
        let mut history = self
            .memory_repo
            .get_recent_conversations(&remote, HISTORY_TURN_LIMIT)?;
        // One turn the provider refuses would fail every later request too.
        history.retain(|turn| {
            !turn.content.trim().is_empty() && turn.content.chars().count() <= MAX_TURN_CHARS
        });
        let mut bytes: usize = history.iter().map(|turn| turn.content.len()).sum();
        while bytes > 32_000 && history.len() > 2 {
            bytes -= history.remove(0).content.len();
        }
        // The turn limit and the trim can both cut between a question and its
        // answer; providers require the first turn to be the user's.
        // Consecutive same-role turns (old failed asks) are accepted as they are.
        while history.first().is_some_and(|turn| turn.role != Role::User) {
            history.remove(0);
        }
        Ok(BuiltContext {
            history,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_history_excludes_legacy_memory_other_owners_and_other_contexts() {
        use crate::storage::Database;
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("privacy.db"), "fixture-pass").unwrap());
        db.run_migrations().unwrap();
        let memory = Arc::new(JarvisMemoryRepository::new(db.clone()));
        let builder = ContextBuilder::new(memory.clone());
        let owner = UserId::new();
        let other = UserId::new();
        let context = JarvisContext::general();
        let remote = context.for_remote(&owner);
        assert_eq!(remote.for_remote(&owner), remote);
        for (ctx, text) in [
            (context.clone(), "legacy private conversation"),
            (context.for_remote(&other), "other owner conversation"),
            (
                JarvisContext::channel(crate::domain::ChannelId::new()).for_remote(&owner),
                "other channel conversation",
            ),
            (remote.clone(), "permitted remote history"),
        ] {
            memory
                .insert_conversation(&JarvisConversation::user_message(&ctx, text.into()))
                .unwrap();
        }
        let built = builder.build_remote(&context, &owner).unwrap();
        assert_eq!(built.history.len(), 1);
        assert_eq!(built.history[0].content, "permitted remote history");
        assert_eq!(
            memory.get_recent_conversations(&context, 10).unwrap().len(),
            1
        );
    }

    /// History as `build_remote` returns it for the given stored turns.
    fn built(turns: &[(Role, String)]) -> Vec<(Role, String)> {
        use crate::storage::Database;
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("trim.db"), "fixture-pass").unwrap());
        db.run_migrations().unwrap();
        let memory = Arc::new(JarvisMemoryRepository::new(db));
        let owner = UserId::new();
        let context = JarvisContext::general();
        let remote = context.for_remote(&owner);
        for (at, (role, text)) in turns.iter().enumerate() {
            let mut turn = JarvisConversation::new(&remote, *role, text.clone());
            turn.timestamp = at as u64 + 1;
            memory.insert_conversation(&turn).unwrap();
        }
        ContextBuilder::new(memory)
            .build_remote(&context, &owner)
            .unwrap()
            .history
            .into_iter()
            .map(|turn| (turn.role, turn.content))
            .collect()
    }

    #[test]
    fn trimmed_history_always_starts_with_the_user() {
        // Byte trim: dropping the first question leaves its answer in front.
        let long = "x".repeat(9_000);
        let turns: Vec<_> = [Role::User, Role::Assistant, Role::User, Role::Assistant]
            .into_iter()
            .map(|role| (role, long.clone()))
            .collect();
        let history = built(&turns);
        assert_eq!(history.len(), 2);
        assert!(history[0].0 == Role::User);

        // Turn limit: an odd row count puts an answer at the cut.
        let mut turns = Vec::new();
        for n in 0..40 {
            turns.push((Role::User, format!("q{n}")));
            turns.push((Role::Assistant, format!("a{n}")));
        }
        turns.push((Role::User, "orphan".into()));
        let history = built(&turns);
        assert_eq!(history.len(), HISTORY_TURN_LIMIT as usize - 1);
        assert!(history[0].0 == Role::User);
        assert_eq!(history[0].1, "q11");
    }

    #[test]
    fn stored_turns_a_provider_rejects_are_dropped() {
        let history = built(&[
            (Role::User, "x".repeat(MAX_TURN_CHARS + 1)),
            (Role::Assistant, String::new()),
            (Role::User, " \n".into()),
            (Role::Assistant, "stranded".into()),
            (Role::User, "kept".into()),
            (Role::Assistant, "\t".into()),
        ]);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].1, "kept");
    }
}
