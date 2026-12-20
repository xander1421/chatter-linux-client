//! Small LRU of decoded full-res viewer images, keyed by attachment id.
//!
//! Navigating between open images re-ran the whole decrypt + decode pipeline
//! each time, so `select()` blanked the source and the viewer flashed
//! blank -> low-res thumbnail -> full image on every page turn (the "reload
//! bloom"). This caches the decoded full image per attachment so revisiting one
//! restores it in the same event-loop tick, with no blank and no re-decode.
//!
//! UI-thread only: `slint::Image` is not `Sync`, and every caller is the Slint
//! event loop. GIFs are deliberately NOT cached — they must re-run their own
//! animation flow on revisit, so a cache miss there is correct.
use slint::{ComponentHandle, SharedString};
use std::cell::RefCell;

struct Entry {
    id: String,
    image: slint::Image,
    filename: SharedString,
    size: SharedString,
    bytes: usize,
}

// Plain Vec ring: at most 6 entries and 64 MiB of decoded RGBA pixels.
const CAP: usize = 6;
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

struct ImageLru {
    entries: Vec<Entry>,
    used_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl ImageLru {
    const fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            used_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn contains(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    fn peek_image(&self, id: &str) -> Option<slint::Image> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.image.clone())
    }

    fn put(&mut self, id: &str, image: slint::Image, filename: SharedString, size: SharedString) {
        let bytes = decoded_image_bytes(&image);
        if let Some(index) = self.entries.iter().position(|entry| entry.id == id) {
            let old = self.entries.remove(index);
            self.used_bytes = self.used_bytes.saturating_sub(old.bytes);
        }
        if bytes > self.max_bytes {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.used_bytes.saturating_add(bytes) > self.max_bytes)
        {
            let evicted = self.entries.remove(0);
            self.used_bytes = self.used_bytes.saturating_sub(evicted.bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        self.entries.push(Entry {
            id: id.to_string(),
            image,
            filename,
            size,
            bytes,
        });
    }

    fn touch_and_get(&mut self, id: &str) -> Option<(slint::Image, SharedString, SharedString)> {
        let index = self.entries.iter().position(|entry| entry.id == id)?;
        let entry = self.entries.remove(index);
        let result = (
            entry.image.clone(),
            entry.filename.clone(),
            entry.size.clone(),
        );
        self.entries.push(entry);
        Some(result)
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.used_bytes = 0;
    }
}

fn decoded_image_bytes(image: &slint::Image) -> usize {
    let size = image.size();
    (size.width as usize)
        .saturating_mul(size.height as usize)
        .saturating_mul(4)
}

thread_local! {
    static CACHE: RefCell<ImageLru> = const { RefCell::new(ImageLru::new(CAP, MAX_CACHE_BYTES)) };
}

/// Whether `id` is already cached as a decoded full-res image.
pub(super) fn contains(id: &str) -> bool {
    CACHE.with(|cache| cache.borrow().contains(id))
}

/// Borrow a cheap `slint::Image` handle for `id` if cached, without touching LRU order.
pub(super) fn peek_image(id: &str) -> Option<slint::Image> {
    CACHE.with(|cache| cache.borrow().peek_image(id))
}

/// Cache a decoded full image. Call only for static images, never GIFs.
pub(super) fn put(id: &str, image: slint::Image, filename: SharedString, size: SharedString) {
    CACHE.with(|cache| {
        cache.borrow_mut().put(id, image, filename, size);
    });
}

/// Cache a prefetched neighbor image only while the viewer is still open, so
/// decrypted pixels never linger in RAM after the viewer closes.
pub(super) fn put_if_visible(
    window: &crate::MainWindow,
    id: &str,
    image: slint::Image,
    filename: SharedString,
    size: SharedString,
) -> bool {
    if !window
        .global::<crate::ChatPane>()
        .get_image_viewer_visible()
    {
        return false;
    }
    put(id, image, filename, size);
    true
}

/// On hit, restore the viewer source and chrome from cache (moving the entry to
/// most-recent) and return true, so the caller skips the decrypt/decode. Runs
/// synchronously right after `select()` blanked the source, so the blank never
/// reaches a repaint.
pub(super) fn try_restore(window: &crate::MainWindow, id: &str) -> bool {
    CACHE.with(|cache| {
        let Some((image, filename, size)) = cache.borrow_mut().touch_and_get(id) else {
            return false;
        };
        let pane = window.global::<crate::ChatPane>();
        pane.set_image_viewer_source(image);
        pane.set_image_viewer_filename(filename);
        pane.set_image_viewer_size(size);
        pane.set_image_viewer_visible(true);
        true
    })
}

/// Drop decrypted pixels when the viewer closes, so they do not linger in RAM.
pub(super) fn clear() {
    CACHE.with(|cache| cache.borrow_mut().clear());
    crate::trim_allocator_memory();
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::{Rgba8Pixel, SharedPixelBuffer};

    fn test_image(width: u32, height: u32) -> slint::Image {
        slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(width, height))
    }

    #[test]
    fn evicts_oldest_entries_to_stay_within_decoded_byte_budget() {
        // 100x100 RGBA = 40,000 bytes each; budget fits at most 2 entries (80,000 bytes)
        // even though max_entries is 6.
        let mut cache = ImageLru::new(CAP, 85_000);
        cache.put("a", test_image(100, 100), "a.png".into(), "1 KB".into());
        cache.put("b", test_image(100, 100), "b.png".into(), "1 KB".into());
        assert_eq!(cache.used_bytes, 80_000);
        assert!(cache.contains("a"));
        assert!(cache.contains("b"));

        // Touching "a" makes "b" least-recently-used.
        assert!(cache.touch_and_get("a").is_some());

        // Inserting "c" must evict "b" (oldest), keeping "a" and "c" within budget.
        cache.put("c", test_image(100, 100), "c.png".into(), "1 KB".into());
        assert!(cache.contains("a"));
        assert!(!cache.contains("b"));
        assert!(cache.contains("c"));
        assert!(cache.used_bytes <= cache.max_bytes);
        assert_eq!(cache.used_bytes, 80_000);
    }

    #[test]
    fn single_image_exceeding_byte_budget_is_not_cached_and_clear_resets_bytes() {
        let mut cache = ImageLru::new(CAP, 64 * 1024);
        cache.put("ok", test_image(64, 64), "ok.png".into(), "1 KB".into());
        assert_eq!(cache.used_bytes, 64 * 64 * 4);

        // 256x256 RGBA = 256 KiB > 64 KiB budget: refused without evicting valid entries.
        cache.put(
            "huge",
            test_image(256, 256),
            "huge.png".into(),
            "1 MB".into(),
        );
        assert!(!cache.contains("huge"));
        assert!(cache.contains("ok"));
        assert_eq!(cache.used_bytes, 64 * 64 * 4);

        // Production cap is <= 64 MiB.
        assert!(MAX_CACHE_BYTES <= 64 * 1024 * 1024);

        cache.clear();
        assert!(!cache.contains("ok"));
        assert_eq!(cache.used_bytes, 0);
    }
}
