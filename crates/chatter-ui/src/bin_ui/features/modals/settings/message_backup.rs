//! Settings message backup callbacks.

use super::*;
use std::cmp::Ordering;

pub(super) fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    // ── Message-history backup (L7) ─────────────────────────────────
    // Thin wires only: native file pickers + status text live here; ALL
    // backup logic (KDF, container crypto, dump/import, server RPCs) lives
    // in chatter-core behind the ChatterClient façade methods.

    fn set_message_backup_status(weak: &slint::Weak<MainWindow>, status: String) {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                let settings = w.global::<crate::SettingsPane>();
                settings.set_settings_message_backup_status(status.into());
                settings.set_settings_message_backup_busy(false);
            }
        });
    }

    fn begin_message_backup(weak: &slint::Weak<MainWindow>) -> bool {
        let Some(window) = weak.upgrade() else {
            return false;
        };
        let settings = window.global::<crate::SettingsPane>();
        if settings.get_settings_message_backup_busy() {
            return false;
        }
        settings.set_settings_message_backup_busy(true);
        settings.set_settings_message_backup_status("".into());
        true
    }

    fn cancel_message_backup(weak: &slint::Weak<MainWindow>) {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window
                    .global::<crate::SettingsPane>()
                    .set_settings_message_backup_busy(false);
            }
        });
    }

    // Export to file (save picker → core export)
    let ui_ctx_mb_export = ui_ctx.clone();
    let weak_mb_export = window.as_weak();
    window
        .global::<crate::SettingsPane>()
        .on_settings_export_message_backup(move |passphrase: SharedString| {
            if !begin_message_backup(&weak_mb_export) {
                return;
            }
            let ui_ctx = ui_ctx_mb_export.clone();
            let weak = weak_mb_export.clone();
            let passphrase = passphrase.to_string();
            tokio::spawn(async move {
                #[cfg(target_os = "ios")]
                {
                    let _ = (ui_ctx, passphrase);
                    set_message_backup_status(
                        &weak,
                        "File backup export is not available on iPhone yet.".into(),
                    );
                }
                #[cfg(target_os = "android")]
                {
                    use crate::platform::android::backup_document;
                    let staged =
                        match tempfile::NamedTempFile::new_in(ui_ctx.directories().cache_dir()) {
                            Ok(file) => file,
                            Err(_) => {
                                set_message_backup_status(
                                    &weak,
                                    chatter_i18n::tr("Could not prepare the backup file."),
                                );
                                return;
                            }
                        };
                    let stats = match ui_ctx
                        .export_message_backup(staged.path(), &passphrase)
                        .await
                    {
                        Ok(stats) => stats,
                        Err(_) => {
                            set_message_backup_status(
                                &weak,
                                chatter_i18n::tr(
                                    "Could not export backup. Check available storage and retry.",
                                ),
                            );
                            return;
                        }
                    };
                    match backup_document::create().await {
                        Ok(true) => {
                            // Moves `staged` in, so the file outlives the copy.
                            let written = tokio::task::spawn_blocking(move || {
                                backup_document::write_document(staged.path())
                            })
                            .await;
                            let status = match written {
                                Ok(Ok(())) => {
                                    chatter_i18n::trf("Backup exported ({} rows)", &[&stats.rows])
                                }
                                _ => chatter_i18n::tr("Could not save the backup file."),
                            };
                            set_message_backup_status(&weak, status);
                        }
                        Ok(false) => cancel_message_backup(&weak),
                        Err(_) => set_message_backup_status(
                            &weak,
                            chatter_i18n::tr("Could not open the backup destination."),
                        ),
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    use chatter_core::media::{FileFilter, FilePicker, FilePickerConfig};
                    let Some(path) = crate::bin_ui::ui_helpers::picker_or_cancel(
                        &weak,
                        FilePicker::save_file(
                            FilePickerConfig::new()
                                .with_title(chatter_i18n::tr("Export message backup"))
                                .with_filter(FileFilter::new(
                                    chatter_i18n::tr("Chatter backup"),
                                    vec!["chbk"],
                                ))
                                .with_default_path(
                                    dirs::document_dir()
                                        .or_else(dirs::home_dir)
                                        .unwrap_or_default()
                                        .join(format!(
                                            "chatter-backup-{}.chbk",
                                            chrono::Local::now().format("%Y-%m-%d")
                                        )),
                                ),
                        )
                        .await,
                    ) else {
                        cancel_message_backup(&weak);
                        return; // user cancelled
                    };
                    let status = match ui_ctx.export_message_backup(&path, &passphrase).await {
                        Ok(stats) => chatter_i18n::trf("Backup exported ({} rows)", &[&stats.rows]),
                        Err(_) => chatter_i18n::tr(
                            "Could not export backup. Check available storage and retry.",
                        ),
                    };
                    set_message_backup_status(&weak, status);
                }
            });
        });

    // Restore from file (open picker → core import)
    let ui_ctx_mb_import = ui_ctx.clone();
    let weak_mb_import = window.as_weak();
    window
        .global::<crate::SettingsPane>()
        .on_settings_import_message_backup(move |passphrase: SharedString| {
            if !begin_message_backup(&weak_mb_import) {
                return;
            }
            let ui_ctx = ui_ctx_mb_import.clone();
            let weak = weak_mb_import.clone();
            let passphrase = passphrase.to_string();
            tokio::spawn(async move {
                #[cfg(target_os = "ios")]
                {
                    let _ = (ui_ctx, passphrase);
                    set_message_backup_status(
                        &weak,
                        "File backup restore is not available on iPhone yet.".into(),
                    );
                }
                #[cfg(target_os = "android")]
                {
                    use crate::platform::android::backup_document;
                    match backup_document::open().await {
                        Ok(Some(path)) => {
                            let result = ui_ctx.import_message_backup(&path, &passphrase).await;
                            let _ = tokio::fs::remove_file(&path).await;
                            let status = message_restore_status(result);
                            set_message_backup_status(&weak, status);
                        }
                        Ok(None) => cancel_message_backup(&weak),
                        Err(_) => set_message_backup_status(
                            &weak,
                            chatter_i18n::tr("Could not open the backup file."),
                        ),
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    use chatter_core::media::{FileFilter, FilePicker, FilePickerConfig};
                    let Some(path) = crate::bin_ui::ui_helpers::picker_or_cancel(
                        &weak,
                        FilePicker::pick_file(
                            FilePickerConfig::new()
                                .with_title(chatter_i18n::tr("Restore message backup"))
                                .with_filter(FileFilter::new(
                                    chatter_i18n::tr("Chatter backup"),
                                    vec!["chbk"],
                                )),
                        )
                        .await,
                    ) else {
                        cancel_message_backup(&weak);
                        return; // user cancelled
                    };
                    let status = message_restore_status(
                        ui_ctx.import_message_backup(&path, &passphrase).await,
                    );
                    set_message_backup_status(&weak, status);
                }
            });
        });

    // Back up to server (PIN-keyed, server never sees content)
    let ui_ctx_mb_server = ui_ctx.clone();
    let weak_mb_server = window.as_weak();
    window
        .global::<crate::SettingsPane>()
        .on_settings_server_message_backup(move |pin: SharedString| {
            if !begin_message_backup(&weak_mb_server) {
                return;
            }
            let ui_ctx = ui_ctx_mb_server.clone();
            let weak = weak_mb_server.clone();
            let pin = pin.to_string();
            tokio::spawn(async move {
                let status = match ui_ctx.enable_server_message_backup(&pin).await {
                    Ok(stats) => {
                        chatter_i18n::trf("Server backup updated ({} rows)", &[&stats.rows])
                    }
                    Err(_) => chatter_i18n::tr(
                        "Could not back up messages. Check your connection and PIN, then retry.",
                    ),
                };
                set_message_backup_status(&weak, status);
            });
        });

    // Restore from server (fresh install after login + PIN)
    let ui_ctx_mb_restore = ui_ctx.clone();
    let weak_mb_restore = window.as_weak();
    window
        .global::<crate::SettingsPane>()
        .on_settings_restore_message_backup(move |pin: SharedString| {
            if !begin_message_backup(&weak_mb_restore) {
                return;
            }
            let ui_ctx = ui_ctx_mb_restore.clone();
            let weak = weak_mb_restore.clone();
            let pin = pin.to_string();
            tokio::spawn(async move {
                let status =
                    message_restore_status(ui_ctx.restore_server_message_backup(&pin).await);
                set_message_backup_status(&weak, status);
            });
        });
}

fn message_restore_status(result: Result<ImportSummary, ClientError>) -> String {
    match result {
        Ok(summary) => chatter_i18n::trf(
            "Restored {} rows ({} already present or kept locally)",
            &[&summary.rows_inserted, &summary.rows_skipped],
        ),
        Err(error) => match error.backup_version_mismatch() {
            Some(Ordering::Less) => {
                chatter_i18n::tr("This backup was made by an older version and can't be restored")
            }
            Some(Ordering::Greater) => chatter_i18n::tr(
                "This backup was made by a newer version of Chatter. Update the app to restore it.",
            ),
            _ => chatter_i18n::tr(
                "Could not restore backup. Check your passphrase or PIN, then retry.",
            ),
        },
    }
}
