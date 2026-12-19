//! Slack-style back/forward conversation history (`< · >`) for desktop navigation.
//!
//! All state lives on the Slint UI thread (`thread_local!`): every conversation
//! open callback, deletion cleanup, and logout runs there, so history stays
//! synchronized with the active view without locks that could deadlock across
//! re-entrant `select_conversation` calls.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};

use chatter_core::client::ChatterClient;
use chatter_core::domain::channel::ChannelType;
use chatter_core::domain::ids::ChannelId;
use chatter_core::state::ActiveConversation;

use crate::{MainWindow, NavHistoryEntry};

const MAX_ENTRIES: usize = 64;

#[derive(Default)]
struct NavHistory {
    back: Vec<ActiveConversation>,
    current: Option<ActiveConversation>,
    forward: Vec<ActiveConversation>,
}

impl NavHistory {
    fn visit(&mut self, conv: ActiveConversation) {
        if conv == ActiveConversation::None || self.current == Some(conv) {
            return;
        }
        if let Some(prev) = self.current.replace(conv) {
            if self.back.len() >= MAX_ENTRIES {
                self.back.remove(0);
            }
            self.back.push(prev);
        }
        self.forward.clear();
    }

    fn go_back(&mut self) -> Option<ActiveConversation> {
        let target = self.back.pop()?;
        if let Some(prev) = self.current.replace(target) {
            if self.forward.len() >= MAX_ENTRIES {
                self.forward.remove(0);
            }
            self.forward.push(prev);
        }
        Some(target)
    }

    fn go_forward(&mut self) -> Option<ActiveConversation> {
        let target = self.forward.pop()?;
        if let Some(prev) = self.current.replace(target) {
            if self.back.len() >= MAX_ENTRIES {
                self.back.remove(0);
            }
            self.back.push(prev);
        }
        Some(target)
    }

    fn trail(&self) -> Vec<ActiveConversation> {
        let mut out = Vec::with_capacity(
            self.back.len() + usize::from(self.current.is_some()) + self.forward.len(),
        );
        out.extend_from_slice(&self.back);
        if let Some(cur) = self.current {
            out.push(cur);
        }
        out.extend(self.forward.iter().rev().copied());
        out
    }

    /// Jump directly to chronological `index` (0 = oldest) without discarding
    /// either side of the path. Returns `None` if out of range or already active.
    fn jump_to(&mut self, index: usize) -> Option<ActiveConversation> {
        let trail = self.trail();
        if index >= trail.len() {
            return None;
        }
        if self.current.is_some() && index == self.back.len() {
            return None;
        }
        let target = trail[index];
        self.back = trail[..index].to_vec();
        self.current = Some(target);
        self.forward = trail[index + 1..].iter().rev().copied().collect();
        Some(target)
    }

    /// Entries ordered newest / forward first, current highlighted, oldest / back last.
    fn snapshot_entries(&self) -> Vec<(usize, ActiveConversation, bool, bool)> {
        let back_len = self.back.len();
        let has_current = self.current.is_some();
        let mut entries: Vec<_> = self
            .trail()
            .into_iter()
            .enumerate()
            .map(|(idx, conv)| {
                let is_current = has_current && idx == back_len;
                let is_forward = idx > back_len || (!has_current && idx >= back_len);
                (idx, conv, is_current, is_forward)
            })
            .collect();
        entries.reverse();
        entries
    }

    fn remove(&mut self, conv: ActiveConversation) {
        if conv == ActiveConversation::None {
            return;
        }
        self.back.retain(|&c| c != conv);
        self.back.dedup();
        self.forward.retain(|&c| c != conv);
        self.forward.dedup();
        if self.current == Some(conv) {
            self.current = None;
        } else if let Some(cur) = self.current {
            if self.back.last() == Some(&cur) {
                self.back.pop();
            }
            if self.forward.last() == Some(&cur) {
                self.forward.pop();
            }
        }
    }

    fn clear(&mut self) {
        self.back.clear();
        self.current = None;
        self.forward.clear();
    }

    fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    fn has_entries(&self) -> bool {
        !self.back.is_empty() || self.current.is_some() || !self.forward.is_empty()
    }
}

#[derive(Default)]
struct NavState {
    history: NavHistory,
    navigating: bool,
}

thread_local! {
    static STATE: RefCell<NavState> = RefCell::new(NavState::default());
}

struct NavigatingGuard;

impl NavigatingGuard {
    fn enter() -> Option<Self> {
        STATE.with(|cell| {
            let mut s = cell.borrow_mut();
            if s.navigating {
                return None;
            }
            s.navigating = true;
            Some(Self)
        })
    }
}

impl Drop for NavigatingGuard {
    fn drop(&mut self) {
        STATE.with(|cell| {
            cell.borrow_mut().navigating = false;
        });
    }
}

fn sync_ui(window: &MainWindow) {
    let (can_back, can_forward, has_entries) = STATE.with(|cell| {
        let s = cell.borrow();
        (
            s.history.can_go_back(),
            s.history.can_go_forward(),
            s.history.has_entries(),
        )
    });
    let pane = window.global::<crate::SidebarPane>();
    pane.set_can_navigate_back(can_back);
    pane.set_can_navigate_forward(can_forward);
    pane.set_has_nav_history(has_entries);
    if !has_entries && pane.get_nav_history_menu_open() {
        pane.set_nav_history_menu_open(false);
    }
}

fn resolve_label(ui_ctx: &ChatterClient, conv: ActiveConversation) -> (String, &'static str) {
    match conv {
        ActiveConversation::Channel(id) => {
            if let Some(uid) = ui_ctx.auth_snapshot().current_user_id {
                if ChannelId::from(uid) == id {
                    return (chatter_i18n::tr("Saved messages"), "saved");
                }
            }
            match ui_ctx.get_channel_local(&id) {
                Some(ch) if matches!(ch.channel_type, ChannelType::SavedMessages) => {
                    (chatter_i18n::tr("Saved messages"), "saved")
                }
                Some(ch) if !ch.name.is_empty() => (ch.name, "channel"),
                _ => (chatter_i18n::tr("Channel"), "channel"),
            }
        }
        ActiveConversation::ServerDm { peer_id } => (ui_ctx.display_name(&peer_id), "dm"),
        ActiveConversation::AnonDm(id) => {
            let name = ui_ctx
                .get_anon_dm_conversation(&id)
                .map(|dm| ui_ctx.display_name(&dm.peer_id))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| chatter_i18n::tr("Contact"));
            (name, "anon-dm")
        }
        ActiveConversation::AnonGroup(id) => {
            let name = ui_ctx
                .get_anon_group(&id)
                .map(|g| g.name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| chatter_i18n::tr("Group"));
            (name, "anon-group")
        }
        ActiveConversation::None => (String::new(), "dm"),
    }
}

fn populate_entries(window: &MainWindow, ui_ctx: &ChatterClient) {
    let snapshot = STATE.with(|cell| cell.borrow().history.snapshot_entries());
    let rows: Vec<NavHistoryEntry> = snapshot
        .into_iter()
        .map(|(idx, conv, is_current, is_forward)| {
            let (label, kind) = resolve_label(ui_ctx, conv);
            NavHistoryEntry {
                index: idx as i32,
                label: label.into(),
                kind: kind.into(),
                is_current,
                is_forward,
            }
        })
        .collect();
    let model = Rc::new(VecModel::from(rows));
    window
        .global::<crate::SidebarPane>()
        .set_nav_history_entries(ModelRc::from(model));
}

/// Record a user-initiated conversation switch (ignored while stepping via
/// Back/Forward so the forward stack is preserved).
pub(crate) fn record(weak: &slint::Weak<MainWindow>, conv: ActiveConversation) {
    let changed = STATE.with(|cell| {
        let mut s = cell.borrow_mut();
        if s.navigating {
            return false;
        }
        s.history.visit(conv);
        true
    });
    if changed {
        if let Some(w) = weak.upgrade() {
            sync_ui(&w);
        }
    }
}

/// Drop `conv` from history after it is deleted, left, or closed.
pub(crate) fn remove(window: &MainWindow, conv: ActiveConversation) {
    STATE.with(|cell| cell.borrow_mut().history.remove(conv));
    window
        .global::<crate::SidebarPane>()
        .set_nav_history_menu_open(false);
    sync_ui(window);
}

/// Clear all navigation history (logout, account switch, or Shield mode toggle).
pub(crate) fn clear(window: &MainWindow) {
    STATE.with(|cell| cell.borrow_mut().history.clear());
    let pane = window.global::<crate::SidebarPane>();
    pane.set_nav_history_menu_open(false);
    pane.set_nav_history_entries(ModelRc::new(VecModel::default()));
    sync_ui(window);
}

fn open_target(window: &MainWindow, conv: ActiveConversation) {
    let pane = window.global::<crate::SidebarPane>();
    pane.set_active_tab("chats".into());
    pane.set_mobile_show_chat(true);
    if !super::select_conversation(window, conv) {
        tracing::debug!(
            ?conv,
            "navigation history skipped unselectable conversation"
        );
    }
}

fn step(window: &MainWindow, forward: bool) {
    let Some(_guard) = NavigatingGuard::enter() else {
        return;
    };
    window
        .global::<crate::SidebarPane>()
        .set_nav_history_menu_open(false);
    let target = STATE.with(|cell| {
        let mut s = cell.borrow_mut();
        if forward {
            s.history.go_forward()
        } else {
            s.history.go_back()
        }
    });
    sync_ui(window);
    if let Some(conv) = target {
        open_target(window, conv);
    }
}

fn jump_to(window: &MainWindow, index: i32) {
    let Ok(idx) = usize::try_from(index) else {
        return;
    };
    let Some(_guard) = NavigatingGuard::enter() else {
        return;
    };
    let target = STATE.with(|cell| cell.borrow_mut().history.jump_to(idx));
    sync_ui(window);
    if let Some(conv) = target {
        open_target(window, conv);
    }
}

/// Wire `SidebarPane` navigation-history callbacks (`<`, `·`, `>`, jump).
pub(crate) fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let pane = window.global::<crate::SidebarPane>();

    let weak_back = window.as_weak();
    pane.on_navigate_back(move || {
        if let Some(w) = weak_back.upgrade() {
            step(&w, false);
        }
    });

    let weak_fwd = window.as_weak();
    pane.on_navigate_forward(move || {
        if let Some(w) = weak_fwd.upgrade() {
            step(&w, true);
        }
    });

    let weak_toggle = window.as_weak();
    let toggle_ctx = ui_ctx.clone();
    pane.on_toggle_nav_history(move || {
        let Some(w) = weak_toggle.upgrade() else {
            return;
        };
        let p = w.global::<crate::SidebarPane>();
        if p.get_nav_history_menu_open() {
            p.set_nav_history_menu_open(false);
            return;
        }
        let has = STATE.with(|cell| cell.borrow().history.has_entries());
        if !has {
            return;
        }
        populate_entries(&w, &toggle_ctx);
        p.set_row_context_menu_open(false);
        p.set_section_context_menu_open(false);
        p.set_nav_history_menu_open(true);
    });

    let weak_jump = window.as_weak();
    pane.on_navigate_history_to(move |index| {
        if let Some(w) = weak_jump.upgrade() {
            jump_to(&w, index);
        }
    });

    sync_ui(window);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::domain::ids::UserId;

    fn ch() -> ActiveConversation {
        ActiveConversation::Channel(ChannelId::new())
    }

    fn dm() -> ActiveConversation {
        ActiveConversation::ServerDm {
            peer_id: UserId::new(),
        }
    }

    #[test]
    fn back_forward_and_branch_truncation() {
        let (a, b, c, d) = (ch(), dm(), ch(), dm());
        let mut h = NavHistory::default();
        assert!(!h.can_go_back() && !h.can_go_forward() && !h.has_entries());

        h.visit(ActiveConversation::None);
        h.visit(a);
        assert!(!h.can_go_back() && !h.can_go_forward() && h.has_entries());

        h.visit(a);
        assert!(!h.can_go_back());

        h.visit(b);
        h.visit(c);
        assert!(h.can_go_back() && !h.can_go_forward());

        assert_eq!(h.go_back(), Some(b));
        assert!(h.can_go_back() && h.can_go_forward());
        assert_eq!(h.go_back(), Some(a));
        assert!(!h.can_go_back() && h.can_go_forward());
        assert_eq!(h.go_back(), None);

        assert_eq!(h.go_forward(), Some(b));
        h.visit(d);
        assert!(h.can_go_back() && !h.can_go_forward());
        assert_eq!(h.go_forward(), None);
        assert_eq!(h.go_back(), Some(b));
    }

    #[test]
    fn snapshot_and_jump_preserve_full_path() {
        let (a, b, c, d) = (ch(), dm(), ch(), dm());
        let mut h = NavHistory::default();
        h.visit(a);
        h.visit(b);
        h.visit(c);
        h.visit(d);
        assert_eq!(h.go_back(), Some(c));
        assert_eq!(h.go_back(), Some(b));

        // Newest/forward first: d (fwd), c (fwd), b (current), a (back)
        let snap = h.snapshot_entries();
        assert_eq!(
            snap,
            vec![
                (3, d, false, true),
                (2, c, false, true),
                (1, b, true, false),
                (0, a, false, false),
            ]
        );

        // Jumping to current is a no-op.
        assert_eq!(h.jump_to(1), None);
        // Jumping to newest forward keeps a, b, c in back stack.
        assert_eq!(h.jump_to(3), Some(d));
        assert_eq!(h.back, vec![a, b, c]);
        assert!(h.forward.is_empty());
        // Jumping to oldest back keeps d, c, b in forward stack.
        assert_eq!(h.jump_to(0), Some(a));
        assert!(h.back.is_empty());
        assert_eq!(h.go_forward(), Some(b));
        assert_eq!(h.jump_to(99), None);
    }

    #[test]
    fn remove_collapses_duplicates_and_avoids_self_hop() {
        let (a, b, c) = (ch(), ch(), ch());
        let mut h = NavHistory::default();
        h.visit(a);
        h.visit(b);
        h.visit(a);
        h.remove(b);
        assert!(!h.can_go_back());

        h.visit(b);
        h.visit(c);
        h.remove(c);
        assert_eq!(h.current, None);
        assert_eq!(h.go_back(), Some(b));
        assert_eq!(h.go_back(), Some(a));
        assert_eq!(h.go_back(), None);
    }

    #[test]
    fn bounded_capacity_drops_oldest() {
        let mut h = NavHistory::default();
        let first = ch();
        h.visit(first);
        for _ in 0..=MAX_ENTRIES {
            h.visit(ch());
        }
        assert_eq!(h.back.len(), MAX_ENTRIES);
        assert!(!h.back.contains(&first));
    }
}
