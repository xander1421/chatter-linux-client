//! Explicit user-tap web destinations; never launch message text automatically.
use crate::MainWindow;
use chatter_core::client::ChatterClient;
use chatter_core::domain::link::link_needs_confirmation;
use chatter_core::state::ActiveConversation;
use chatter_core::ui::markdown::safe_web_url;
use slint::ComponentHandle;
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkConfirmation {
    prompt: String,
    target_url: String,
}

fn is_shield_or_secret_chat(anon_mode_enabled: bool, conversation: &ActiveConversation) -> bool {
    anon_mode_enabled
        || matches!(
            conversation,
            ActiveConversation::AnonDm(_) | ActiveConversation::AnonGroup(_)
        )
}

fn confirmation_for_link(
    display_text: &str,
    target_url: &str,
    anon_mode_enabled: bool,
    conversation: &ActiveConversation,
) -> Option<LinkConfirmation> {
    let canonical = url::Url::parse(target_url).ok()?.to_string();
    let deceptive = link_needs_confirmation(display_text, target_url);
    if is_shield_or_secret_chat(anon_mode_enabled, conversation) {
        let shown_url = deceptive.unwrap_or(canonical);
        let warning = chatter_i18n::tr(
            "Warning: opening in an external browser bypasses Tor/Shield and may reveal your IP. Copy link below or tap Open:",
        );
        return Some(LinkConfirmation {
            prompt: format!("{warning}\n{shown_url}"),
            target_url: shown_url,
        });
    }
    deceptive.map(|shown_url| LinkConfirmation {
        prompt: shown_url.clone(),
        target_url: shown_url,
    })
}

fn resolve_confirmed_url(value: &str, pending: Option<LinkConfirmation>) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if let Some(confirmation) = pending {
        if confirmation.prompt == value {
            return safe_web_url(&confirmation.target_url);
        }
    }
    safe_web_url(value)
}

pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let pending: Arc<Mutex<Option<LinkConfirmation>>> = Arc::new(Mutex::new(None));

    let weak = window.as_weak();
    let client = ui_ctx.clone();
    let pending_open = pending.clone();
    window
        .global::<crate::ChatPane>()
        .on_open_message_link(move |value, display_text| {
            if let Some(id) = value.as_str().strip_prefix("chatter-mention:") {
                let Ok(user_id) = id.parse::<chatter_core::domain::ids::UserId>() else {
                    return;
                };
                let Some(w) = weak.upgrade() else {
                    return;
                };
                crate::bin_ui::features::modals::open_user_profile_in_conversation(
                    &w,
                    &user_id,
                    Some(&client),
                    client.active_conversation(),
                );
                crate::bin_ui::features::back::push(&w, "user-profile");
                return;
            }
            let Some(url) = safe_web_url(value.as_str()) else {
                return;
            };
            let conversation = client.active_conversation();
            if let Some(confirmation) = confirmation_for_link(
                display_text.as_str(),
                &url,
                client.anon_mode_enabled(),
                &conversation,
            ) {
                if let Some(w) = weak.upgrade() {
                    let prompt = confirmation.prompt.clone();
                    *pending_open.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(confirmation);
                    w.global::<crate::ChatPane>()
                        .set_link_confirm_url(prompt.into());
                }
                return;
            }
            open_web_link(&url);
        });

    let weak = window.as_weak();
    window
        .global::<crate::ChatPane>()
        .on_confirm_open_message_link(move || {
            let Some(w) = weak.upgrade() else {
                return;
            };
            let pane = w.global::<crate::ChatPane>();
            let value = pane.get_link_confirm_url();
            pane.set_link_confirm_url("".into());
            let stashed = pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(url) = resolve_confirmed_url(value.as_str(), stashed) {
                open_web_link(&url);
            }
        });
}

fn open_web_link(url: &str) {
    #[cfg(target_os = "android")]
    let result = crate::platform::android::media::open_web_link(url);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let result = chatter_core::system::ExternalOpener
        .open_url(url)
        .map_err(|_| ());
    #[cfg(target_os = "ios")]
    let result: Result<(), ()> = Err(());
    if result.is_err() {
        tracing::warn!("Browser launch failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::domain::ids::{ChannelId, UserId};
    use chatter_core::prelude::{AnonDmId, AnonGroupId};

    #[test]
    fn normal_chat_preserves_existing_confirmation_rules() {
        let regular_chats = [
            ActiveConversation::None,
            ActiveConversation::Channel(ChannelId::new()),
            ActiveConversation::ServerDm {
                peer_id: UserId::new(),
            },
        ];
        for conv in &regular_chats {
            assert_eq!(
                confirmation_for_link("https://example.org", "https://example.org", false, conv),
                None,
                "normal non-deceptive link in regular chat should open directly"
            );
            let deceptive = confirmation_for_link(
                "https://mybank.example",
                "https://evil.example",
                false,
                conv,
            )
            .expect("deceptive link must still confirm");
            assert_eq!(deceptive.prompt, "https://evil.example/");
            assert_eq!(deceptive.target_url, "https://evil.example/");
        }
    }

    #[test]
    fn shield_mode_always_confirms_even_normal_links_with_tor_warning() {
        let conv = ActiveConversation::Channel(ChannelId::new());
        let confirmation =
            confirmation_for_link("https://example.org", "https://example.org", true, &conv)
                .expect("Shield mode must always require confirmation");
        assert!(
            confirmation.prompt.contains("Tor/Shield"),
            "warning must explain Tor/Shield bypass: {}",
            confirmation.prompt
        );
        assert!(
            confirmation.prompt.contains("https://example.org/"),
            "warning must display target URL for copying: {}",
            confirmation.prompt
        );
        assert_eq!(confirmation.target_url, "https://example.org/");
        assert_eq!(
            resolve_confirmed_url(&confirmation.prompt, Some(confirmation.clone())),
            Some("https://example.org/".into())
        );
    }

    #[test]
    fn anon_dm_and_anon_group_always_confirm_even_when_global_shield_is_off() {
        for conv in [
            ActiveConversation::AnonDm(AnonDmId::new()),
            ActiveConversation::AnonGroup(AnonGroupId::new()),
        ] {
            let confirmation = confirmation_for_link(
                "https://example.org/docs",
                "https://example.org/docs",
                false,
                &conv,
            )
            .expect("secret/anon conversations must always require confirmation");
            assert!(confirmation.prompt.contains("Tor/Shield"));
            assert_eq!(confirmation.target_url, "https://example.org/docs");
            assert_eq!(
                resolve_confirmed_url(&confirmation.prompt, Some(confirmation.clone())),
                Some("https://example.org/docs".into())
            );
        }
    }

    #[test]
    fn empty_or_mismatched_prompt_falls_back_safely() {
        let conv = ActiveConversation::AnonDm(AnonDmId::new());
        let confirmation =
            confirmation_for_link("https://example.org", "https://example.org", true, &conv)
                .expect("confirmation required");
        assert_eq!(resolve_confirmed_url("", Some(confirmation.clone())), None);
        assert_eq!(
            resolve_confirmed_url("https://direct.example/path", Some(confirmation)),
            Some("https://direct.example/path".into())
        );
        assert_eq!(resolve_confirmed_url("javascript:alert(1)", None), None);
    }
}
