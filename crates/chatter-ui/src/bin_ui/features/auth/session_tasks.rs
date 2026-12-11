//! Lifecycle manager for session-scoped UI EventBus subscriber tasks.
//!
//! Each authenticated session (startup restore, password login, registration,
//! or device linking) runs 4 background UI event loops:
//! 1. Broad domain event loop (`domain_handler::handle_domain_event`)
//! 2. Anonymous group invite listener (`spawn_anon_group_invite_handler`)
//! 3. Anonymous DM request listener (`spawn_anon_dm_request_handler`, stream 1)
//! 4. Anonymous DM action/receipt listener (`spawn_anon_dm_request_handler`, stream 2)
//!
//! Keeping all 4 `JoinHandle`s in one registry ensures logout, session expiry,
//! and any subsequent re-login abort the previous generation before spawning a
//! fresh one — preventing duplicate read receipts, downloads, and badge updates.

use std::sync::{Arc, Mutex};

use slint::Weak;
use tokio::task::JoinHandle;

use chatter_core::client::ChatterClient;
use chatter_core::events::DomainEvent;

use crate::MainWindow;

/// Holds the active generation of session-scoped background tasks.
pub(crate) struct SessionTaskRegistry {
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl SessionTaskRegistry {
    pub(crate) const fn new() -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
        }
    }

    /// Abort every registered task and clear the registry.
    pub(crate) fn abort_all(&self) {
        let previous = {
            let mut guard = self
                .handles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in previous {
            handle.abort();
        }
    }

    /// Atomically abort all previously registered tasks and install a fresh set.
    ///
    /// Previous tasks are aborted before `spawn` runs so two generations never
    /// overlap on the same EventBus broadcast channel.
    pub(crate) fn replace_with<F>(&self, spawn: F)
    where
        F: FnOnce() -> Vec<JoinHandle<()>>,
    {
        let mut guard = self
            .handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for handle in guard.drain(..) {
            handle.abort();
        }
        *guard = spawn();
    }
}

static SESSION_TASKS: SessionTaskRegistry = SessionTaskRegistry::new();

/// Abort all active session UI EventBus subscriber tasks.
///
/// Called on explicit logout, remote session expiry/revocation, and shutdown.
pub(crate) fn abort_session_event_subscribers() {
    SESSION_TASKS.abort_all();
}

/// Abort any previous generation of UI EventBus subscriber tasks and spawn the
/// fresh set of 4 session-scoped listeners.
///
/// Pass `pre_subscribed_domain_rx` when the caller subscribed to
/// `ui_ctx.subscribe_events()` before `client.start().await` so early startup
/// events are not missed.
pub(crate) fn restart_session_event_subscribers(
    weak_window: Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    pre_subscribed_domain_rx: Option<tokio::sync::broadcast::Receiver<DomainEvent>>,
) {
    SESSION_TASKS.replace_with(|| {
        let mut domain_rx =
            pre_subscribed_domain_rx.unwrap_or_else(|| ui_ctx.subscribe_events());
        let weak_for_domain = weak_window.clone();
        let ui_ctx_for_domain = ui_ctx.clone();
        let domain_handle = tokio::spawn(async move {
            loop {
                match domain_rx.recv().await {
                    Ok(event) => {
                        super::inbox::domain_handler::handle_domain_event(
                            event,
                            &weak_for_domain,
                            &ui_ctx_for_domain,
                        )
                        .await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(dropped_count = n, "Domain event receiver lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let group_invite_handle =
            crate::bin_ui::features::modals::spawn_anon_group_invite_handler(
                weak_window.clone(),
                ui_ctx,
            );
        let [dm_request_handle, dm_action_handle] =
            crate::bin_ui::features::modals::spawn_anon_dm_request_handler(
                weak_window.clone(),
                ui_ctx,
            );

        vec![
            domain_handle,
            group_invite_handle,
            dm_request_handle,
            dm_action_handle,
        ]
    });

    // One-shot refresh of pending channel invites (not a recurring subscriber loop).
    crate::bin_ui::features::modals::load_channel_invites(weak_window, ui_ctx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::broadcast;

    fn spawn_counting_subscribers(
        tx: &broadcast::Sender<u32>,
        received: &Arc<AtomicUsize>,
        count: usize,
    ) -> Vec<JoinHandle<()>> {
        (0..count)
            .map(|_| {
                let mut rx = tx.subscribe();
                let counter = received.clone();
                tokio::spawn(async move {
                    while rx.recv().await.is_ok() {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect()
    }

    #[tokio::test]
    async fn replacing_subscribers_aborts_previous_generation_cleanly() {
        let registry = SessionTaskRegistry::new();
        let (tx, _) = broadcast::channel::<u32>(16);

        let gen1_hits = Arc::new(AtomicUsize::new(0));
        registry.replace_with(|| spawn_counting_subscribers(&tx, &gen1_hits, 4));
        tokio::task::yield_now().await;

        assert_eq!(tx.receiver_count(), 4);
        let _ = tx.send(1);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(gen1_hits.load(Ordering::SeqCst), 4);

        // Simulate re-login without explicit logout: gen 1 must be aborted before gen 2 runs.
        let gen2_hits = Arc::new(AtomicUsize::new(0));
        registry.replace_with(|| spawn_counting_subscribers(&tx, &gen2_hits, 4));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        assert_eq!(tx.receiver_count(), 4);
        let _ = tx.send(2);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(gen1_hits.load(Ordering::SeqCst), 4);
        assert_eq!(gen2_hits.load(Ordering::SeqCst), 4);

        // Simulate logout: all 4 subscribers abort and receiver count drops to 0.
        registry.abort_all();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(tx.receiver_count(), 0);
        let _ = tx.send(3);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(gen2_hits.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn repeated_logout_login_cycles_never_accumulate_subscribers() {
        let registry = SessionTaskRegistry::new();
        let (tx, _) = broadcast::channel::<u32>(16);
        let total_hits = Arc::new(AtomicUsize::new(0));

        for _ in 0..5 {
            registry.replace_with(|| spawn_counting_subscribers(&tx, &total_hits, 4));
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert_eq!(tx.receiver_count(), 4);
            registry.abort_all();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            assert_eq!(tx.receiver_count(), 0);
        }

        // Final login: exactly 4 active subscribers should process a single event.
        registry.replace_with(|| spawn_counting_subscribers(&tx, &total_hits, 4));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let _ = tx.send(99);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(total_hits.load(Ordering::SeqCst), 4);

        registry.abort_all();
    }
}
