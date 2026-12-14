use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static VERIFYING_PEERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(super) fn verification_pending_for(user_id: &UserId) -> bool {
    VERIFYING_PEERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&user_id.to_string())
}

fn finish_verification(profile_user_id: &str) {
    VERIFYING_PEERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|id| id != profile_user_id);
}

pub(super) fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    // The number lives in the modal. Keep its session revision per window.
    let displayed_revision = Arc::new(AtomicU64::new(0));
    let loaded_revision = displayed_revision.clone();
    // View safety number — generates and displays the 60-digit fingerprint
    let weak_window = window.as_weak();
    let ui_ctx_safety = ui_ctx.clone();
    window
        .global::<crate::ModalHostState>()
        .on_profile_view_safety_number(move || {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_safety.clone();
            let revision = ui_ctx.session_revision();
            let loaded_revision = loaded_revision.clone();

            let profile_user_id = weak.upgrade().map(|w| {
                w.global::<crate::ModalHostState>()
                    .get_profile_user_id()
                    .to_string()
            });
            let profile_user_id = match profile_user_id {
                Some(id) if !id.is_empty() => id,
                _ => {
                    tracing::error!("No profile user ID for safety number");
                    return;
                }
            };

            tokio::spawn(async move {
                let peer_id: UserId = match profile_user_id.parse() {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::error!("Invalid user ID for safety number: {}", e);
                        return;
                    }
                };

                match ui_ctx.get_safety_number(&peer_id).await {
                    Ok(safety_number) => {
                        // 12 groups of 5 digits as Signal lays them out: three
                        // rows of four, so the number never wraps 7 + 5.
                        let groups: Vec<String> = safety_number
                            .chars()
                            .collect::<Vec<_>>()
                            .chunks(5)
                            .map(|chunk| chunk.iter().collect::<String>())
                            .collect();
                        let formatted = groups
                            .chunks(4)
                            .map(|row| row.join(" "))
                            .collect::<Vec<_>>()
                            .join("\n");

                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade().filter(|w| {
                                ui_ctx.session_is_current(revision)
                                    && w.global::<crate::ModalHostState>()
                                        .get_profile_user_id()
                                        .as_str()
                                        == profile_user_id.as_str()
                            }) {
                                loaded_revision.store(revision, Ordering::Relaxed);
                                w.global::<crate::ModalHostState>()
                                    .set_profile_safety_number(formatted.into());
                                w.global::<crate::ModalHostState>()
                                    .set_profile_show_safety_number(true);
                            }
                        });
                    }
                    Err(e) => {
                        tracing::error!("Failed to generate safety number: {}", e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade().filter(|w| {
                                ui_ctx.session_is_current(revision)
                                    && w.global::<crate::ModalHostState>()
                                        .get_profile_user_id()
                                        .as_str()
                                        == profile_user_id.as_str()
                            }) {
                                w.set_toast_message(
                                    chatter_i18n::tr(
                                        "Could not load the safety number. Try again.",
                                    )
                                    .into(),
                                );
                                w.set_toast_variant("error".into());
                                w.set_toast_visible(true);
                            }
                        });
                    }
                }
            });
        });

    // Toggle verified state
    let weak_window = window.as_weak();
    let ui_ctx_verify = ui_ctx.clone();
    window
        .global::<crate::ModalHostState>()
        .on_profile_toggle_verified(move || {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_verify.clone();

            let (profile_user_id, currently_verified, shown) = match weak.upgrade() {
                Some(w) => {
                    let state = w.global::<crate::ModalHostState>();
                    if state.get_profile_verification_pending() || !state.get_profile_show_safety_number() {
                        return;
                    }
                    (state.get_profile_user_id().to_string(), state.get_profile_is_verified(), state.get_profile_safety_number().to_string())
                }
                None => {
                    tracing::debug!("Profile verification tap ignored: window closed");
                    return;
                }
            };

            let revision = displayed_revision.load(Ordering::Relaxed);
            let Some(expected) = displayed_number(&shown) else {
                return;
            };
            if profile_user_id.is_empty() {
                tracing::debug!("Profile verification tap ignored: no profile user");
                return;
            }

            let peer_id: UserId = match profile_user_id.parse() {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!("Invalid user ID for verification toggle: {}", e);
                    return;
                }
            };

            {
                let mut verifying = VERIFYING_PEERS.lock().unwrap_or_else(|e| e.into_inner());
                if verifying.contains(&profile_user_id) {
                    return;
                }
                verifying.push(profile_user_id.clone());
            }

            if let Some(w) = weak.upgrade() {
                w.global::<crate::ModalHostState>()
                    .set_profile_verification_pending(true);
            }

            tokio::spawn(async move {
                let result = if currently_verified {
                    ui_ctx.mark_peer_unverified(&peer_id, revision).await
                } else {
                    ui_ctx.verify_peer_safety_number(&peer_id, revision, &expected).await
                };
                let changed = result.is_err() && !currently_verified
                    && ui_ctx.session_is_current(revision)
                    && ui_ctx.get_safety_number(&peer_id).await.is_ok_and(|now| now != expected);
                let _ = slint::invoke_from_event_loop(move || {
                    finish_verification(&profile_user_id);
                    let Some(w) = weak.upgrade() else { return };
                    let state = w.global::<crate::ModalHostState>();
                    if state.get_profile_user_id().as_str() != profile_user_id.as_str() {
                        return;
                    }
                    state.set_profile_verification_pending(false);
                    if !ui_ctx.session_is_current(revision)
                        || state.get_profile_safety_number().as_str() != shown.as_str()
                    {
                        return;
                    }
                    match result {
                        Ok(()) => state.set_profile_is_verified(!currently_verified),
                        Err(error) => {
                            tracing::error!(%error, "Failed to change peer verification");
                            // Force a fresh comparison before the next attempt.
                            state.set_profile_safety_number("".into());
                            state.set_profile_show_safety_number(false);
                            let message = if changed {
                                state.set_profile_is_verified(false);
                                state.invoke_profile_view_safety_number();
                                chatter_i18n::tr("Safety number changed. Compare the new number before verifying.")
                            } else {
                                chatter_i18n::tr("Could not change verification. Try again.")
                            };
                            w.set_toast_message(message.into());
                            w.set_toast_variant("error".into());
                            w.set_toast_visible(true);
                        }
                    }
                });
            });
        });
}

fn displayed_number(shown: &str) -> Option<String> {
    let digits = shown.replace([' ', '\n'], "");
    (digits.len() == 60 && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

#[cfg(test)]
mod tests {
    use super::displayed_number;

    #[test]
    fn displayed_number_preserves_digits_and_rejects_incomplete_input() {
        let row = "01234 56789 01234 56789";
        let shown = [row; 3].join("\n");
        assert_eq!(displayed_number(&shown), Some("0123456789".repeat(6)));
        assert_eq!(displayed_number(""), None);
        assert_eq!(displayed_number(row), None);
        assert_eq!(displayed_number(&shown.replace('0', "x")), None);
    }
}
