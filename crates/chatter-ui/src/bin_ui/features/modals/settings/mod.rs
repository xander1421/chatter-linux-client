//! Settings modal callbacks.

mod account;
mod ai;
mod appearance;
mod message_backup;
mod notifications;
mod privacy;
mod recovery;

use std::sync::Arc;

use slint::{ComponentHandle, Model, SharedString};

use chatter_core::client::{ChatterClient, ClientError, ImportSummary};

use crate::MainWindow;

const COMPRESSED_THIRD_PARTY_NOTICES: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/third_party_notices.lz77"));

fn decompress_lz77(src: &[u8]) -> Option<Vec<u8>> {
    const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
    if src.len() < 4 {
        return None;
    }
    let expected_len = u32::from_le_bytes([src[0], src[1], src[2], src[3]]) as usize;
    if expected_len > MAX_OUTPUT_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(expected_len);
    let mut i = 4usize;
    while i < src.len() {
        let tag = src[i];
        i += 1;
        if tag < 0x80 {
            let len = (tag as usize) + 1;
            let end = i.checked_add(len)?;
            if end > src.len() || out.len().checked_add(len)? > expected_len {
                return None;
            }
            out.extend_from_slice(&src[i..end]);
            i = end;
        } else {
            let len = ((tag & 0x7F) as usize) + 3;
            if i + 2 > src.len() || out.len().checked_add(len)? > expected_len {
                return None;
            }
            let dist = u16::from_le_bytes([src[i], src[i + 1]]) as usize;
            i += 2;
            if dist == 0 || dist > out.len() {
                return None;
            }
            for _ in 0..len {
                let byte = out[out.len() - dist];
                out.push(byte);
            }
        }
    }
    (out.len() == expected_len).then_some(out)
}

fn load_third_party_notices() -> Vec<SharedString> {
    let Some(text) = decompress_lz77(COMPRESSED_THIRD_PARTY_NOTICES)
        .and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        tracing::error!("Failed to decompress bundled THIRD_PARTY_NOTICES");
        return Vec::new();
    };
    // One row per blank-line-separated block: the list only lays out
    // what is on screen, where one 2 MB text field took seconds.
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(SharedString::from)
        .collect()
}

/// Decompress and populate third-party license notices lazily when the
/// Licenses modal is opened (avoids holding ~2 MiB of Strings in RAM at boot).
pub(crate) fn populate_third_party_notices(window: &MainWindow) {
    let host = window.global::<crate::ModalHostState>();
    if host.get_third_party_notices().row_count() > 0 {
        return;
    }
    host.set_third_party_notices(slint::ModelRc::new(slint::VecModel::from(
        load_third_party_notices(),
    )));
}

/// Drop the decompressed third-party notices model when the Licenses modal closes.
pub(crate) fn clear_third_party_notices(window: &MainWindow) {
    window
        .global::<crate::ModalHostState>()
        .set_third_party_notices(slint::ModelRc::default());
    crate::trim_allocator_memory();
}

pub fn wire_settings_callbacks(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    if let Some((height, width)) = ui_ctx.composer_keyboard_geometry() {
        window.set_remembered_keyboard_height_px(height);
        window.set_remembered_keyboard_width_px(width);
    }
    let ui_ctx_keyboard = ui_ctx.clone();
    window.on_composer_keyboard_height_learned(move |height, width| {
        if let Err(error) = ui_ctx_keyboard.set_composer_keyboard_geometry(height, width) {
            tracing::warn!("Failed to save keyboard geometry: {error}");
        }
    });

    account::wire_credentials(window, ui_ctx);
    privacy::wire_preferences(window, ui_ctx);
    appearance::wire(window, ui_ctx);
    notifications::wire(window, ui_ctx);
    privacy::wire_identity(window, ui_ctx);
    recovery::wire_pin(window, ui_ctx);
    message_backup::wire(window, ui_ctx);
    recovery::wire_codes(window, ui_ctx);
    account::wire_profile_and_deletion(window, ui_ctx);
    ai::wire(window, ui_ctx);
}

#[cfg(test)]
mod third_party_notices_tests {
    use super::*;

    #[test]
    fn compressed_third_party_notices_roundtrip_matches_source_losslessly() {
        let source_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../assets/licenses/THIRD_PARTY_NOTICES.txt");
        let original = std::fs::read(&source_path).expect("read THIRD_PARTY_NOTICES.txt");
        assert!(
            COMPRESSED_THIRD_PARTY_NOTICES.len() < 512 * 1024,
            "expected compressed notices < 512 KiB, got {} bytes",
            COMPRESSED_THIRD_PARTY_NOTICES.len()
        );
        let restored = decompress_lz77(COMPRESSED_THIRD_PARTY_NOTICES)
            .expect("bundled notices must decompress");
        assert_eq!(restored, original);
        assert!(!load_third_party_notices().is_empty());
    }
}
