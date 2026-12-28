//! Emoji picker callbacks for the composer and reactions. The table, search,
//! skin tones and recents are core's (`chatter_core::ui::emoji_data`, and
//! `ChatterClient::recent_emoji` for the signed-in account's history).

use std::sync::Arc;

use slint::{ComponentHandle, ModelRc, VecModel};

use chatter_core::client::ChatterClient;
use chatter_core::ui::emoji_data::{self, PEOPLE_CATEGORY, PickerEmoji, RECENT_CATEGORY};

use crate::{EmojiData, MainWindow};

/// Build one listing from the signed-in account's recent emoji, for
/// publishing right away. The scope is captured once, core reads for it (and
/// returns nothing once it is stale), and if the account or session changed
/// by the time the result is about to be published, the listing is built
/// again without history, so a sign-out or switch between read and publish
/// never shows one account's picks to another.
fn with_recent_emoji<R>(ui_ctx: &ChatterClient, build: impl Fn(&[String]) -> R) -> R {
    const NONE: &[String] = &[];
    let Some(scope) = ui_ctx.picker_history_scope() else {
        return build(NONE);
    };
    let built = build(&ui_ctx.recent_emoji(scope));
    if ui_ctx.picker_scope_is_current(scope) {
        built
    } else {
        build(NONE)
    }
}

fn model(emojis: Vec<PickerEmoji>) -> ModelRc<EmojiData> {
    ModelRc::new(VecModel::from(
        emojis
            .into_iter()
            .map(|e| EmojiData {
                emoji: e.emoji.into(),
                name: e.name.into(),
                category: e.category,
            })
            .collect::<Vec<_>>(),
    ))
}

/// A fresh reaction picker: Recent when the account has picked anything,
/// otherwise Smileys, with the search cleared.
pub fn show_reaction_picker_start(w: &MainWindow, ui_ctx: &ChatterClient) {
    let (category, emojis) =
        with_recent_emoji(ui_ctx, |recent| emoji_data::initial_listing(recent, 0));
    w.global::<crate::ChatPane>()
        .set_reaction_picker_selected_category(category);
    w.global::<crate::ChatPane>()
        .set_reaction_picker_search_query("".into());
    w.global::<crate::ChatPane>()
        .set_reaction_picker_emojis(model(emojis));
}

/// A fresh composer drawer (closed → open): Recent when the account has
/// picked anything, otherwise Smileys, with the search cleared. Switching
/// tabs inside the open drawer does NOT come through here; each mode keeps
/// its query and category until the drawer closes.
pub fn show_composer_picker_start(w: &MainWindow, ui_ctx: &ChatterClient) {
    let tone = w.global::<crate::ChatPane>().get_composer_emoji_skin_tone();
    let (category, emojis) =
        with_recent_emoji(ui_ctx, |recent| emoji_data::initial_listing(recent, tone));
    w.global::<crate::ChatPane>()
        .set_composer_emoji_category(category);
    w.global::<crate::ChatPane>()
        .set_composer_emoji_search("".into());
    w.global::<crate::ChatPane>()
        .set_composer_emoji_list(model(emojis));
}

/// Wire emoji loader callbacks.
pub fn wire_emoji_loader(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();

    // Initial load — show smileys (category 0) by default
    if let Some(w) = weak.upgrade() {
        w.global::<crate::ChatPane>()
            .set_composer_emoji_list(model(emoji_data::category_emojis(0)));
        w.global::<crate::ChatPane>()
            .set_reaction_picker_emojis(model(emoji_data::category_emojis(0)));
    }

    window
        .global::<crate::ChatPane>()
        .on_composer_emoji_category_changed({
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            move |category| {
                if let Some(w) = weak.upgrade() {
                    let tone = w.global::<crate::ChatPane>().get_composer_emoji_skin_tone();
                    w.global::<crate::ChatPane>().set_composer_emoji_list(model(
                        with_recent_emoji(&ui_ctx, |recent| {
                            emoji_data::listing(category, tone, recent)
                        }),
                    ));
                }
            }
        });

    // Clearing the search returns to the selected tab WITH the selected tone:
    // reloading at tone 0 left the swatch row marking a tone the grid no
    // longer showed.
    window
        .global::<crate::ChatPane>()
        .on_composer_emoji_search_changed({
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            move |query| {
                if let Some(w) = weak.upgrade() {
                    let emojis = if query.is_empty() {
                        with_recent_emoji(&ui_ctx, |recent| {
                            emoji_data::listing(
                                w.global::<crate::ChatPane>().get_composer_emoji_category(),
                                w.global::<crate::ChatPane>().get_composer_emoji_skin_tone(),
                                recent,
                            )
                        })
                    } else {
                        emoji_data::search(&query)
                    };
                    w.global::<crate::ChatPane>()
                        .set_composer_emoji_list(model(emojis));
                }
            }
        });

    // Reaction picker emoji callbacks
    window
        .global::<crate::ChatPane>()
        .on_reaction_picker_category_changed({
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            move |category| {
                if let Some(w) = weak.upgrade() {
                    w.global::<crate::ChatPane>()
                        .set_reaction_picker_emojis(model(with_recent_emoji(&ui_ctx, |recent| {
                            emoji_data::listing(category, 0, recent)
                        })));
                }
            }
        });

    window
        .global::<crate::ChatPane>()
        .on_reaction_picker_search_changed({
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            move |query| {
                if let Some(w) = weak.upgrade() {
                    let emojis = if query.is_empty() {
                        with_recent_emoji(&ui_ctx, |recent| {
                            emoji_data::listing(
                                w.global::<crate::ChatPane>()
                                    .get_reaction_picker_selected_category(),
                                0,
                                recent,
                            )
                        })
                    } else {
                        emoji_data::search(&query)
                    };
                    w.global::<crate::ChatPane>()
                        .set_reaction_picker_emojis(model(emojis));
                }
            }
        });

    // Record the pick for the signed-in account and insert at the saved
    // composer caret/selection.
    window
        .global::<crate::ChatPane>()
        .on_composer_emoji_selected({
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            move |emoji| {
                if let Some(w) = weak.upgrade() {
                    // Inserted first; then the pick is remembered for whoever is
                    // signed in at this moment.
                    w.invoke_insert_composer_emoji(emoji.clone());
                    let refresh_recent = w
                        .global::<crate::ChatPane>()
                        .get_composer_emoji_category()
                        == RECENT_CATEGORY
                        && w.global::<crate::ChatPane>()
                            .get_composer_emoji_search()
                            .is_empty();
                    if let Some(scope) = ui_ctx.picker_history_scope() {
                        let ui_ctx = ui_ctx.clone();
                        let emoji_str = emoji.to_string();
                        let weak_recent = weak.clone();
                        tokio::task::spawn_blocking(move || {
                            ui_ctx.record_recent_emoji(scope, &emoji_str);
                            if refresh_recent {
                                let rows = with_recent_emoji(&ui_ctx, |recent| {
                                    emoji_data::listing(RECENT_CATEGORY, 0, recent)
                                });
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(w) = weak_recent.upgrade() {
                                        if w.global::<crate::ChatPane>()
                                            .get_composer_emoji_category()
                                            == RECENT_CATEGORY
                                            && w.global::<crate::ChatPane>()
                                                .get_composer_emoji_search()
                                                .is_empty()
                                        {
                                            w.global::<crate::ChatPane>()
                                                .set_composer_emoji_list(model(rows));
                                        }
                                    }
                                });
                            }
                        });
                    }
                    // Deliberately left OPEN. Picking an emoji for the composer is
                    // usually not the last thing you do — closing after each one
                    // made "😀😀😀" four taps (§112u). Back, or the emoji button,
                    // closes it. The REACTION picker still closes on pick.
                }
            }
        });

    // Skin tone changed — reload People category with selected tone
    window
        .global::<crate::ChatPane>()
        .on_composer_emoji_skin_tone_changed({
            let ui_ctx = ui_ctx.clone();
            move |tone| {
                if let Some(w) = weak.upgrade() {
                    let category = w.global::<crate::ChatPane>().get_composer_emoji_category();
                    if category == PEOPLE_CATEGORY
                        && w.global::<crate::ChatPane>()
                            .get_composer_emoji_search()
                            .is_empty()
                    {
                        w.global::<crate::ChatPane>().set_composer_emoji_list(model(
                            with_recent_emoji(&ui_ctx, |recent| {
                                emoji_data::listing(category, tone, recent)
                            }),
                        ));
                    }
                }
            }
        });
}
