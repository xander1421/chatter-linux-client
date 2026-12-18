//! Fast standalone real-Skia renderer & live desktop preview for MessageComposer.
//! - Default (headless): renders 8 dark/light HiDPI PNGs + contact sheet in ~6s.
//! - `--live` (with `--features live`): opens a real GPU Skia window on desktop.

use i_slint_core::{
    graphics::RequestedGraphicsAPI, partial_renderer::DirtyRegion, renderer::DrawOutcome,
};
use i_slint_renderer_skia::{SkiaRenderer, SkiaSharedContext, Surface};
#[cfg(feature = "live")]
use slint::Model;
use slint::{
    ComponentHandle, Image, LogicalSize, ModelRc, PhysicalSize, Rgba8Pixel, SharedPixelBuffer,
    VecModel, Window, WindowSize,
    platform::{Platform, PlatformError, Renderer, WindowAdapter, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
};

slint::include_modules!();

struct RasterSurface(Rc<RefCell<skia_safe::Surface>>);

impl Surface for RasterSurface {
    fn new(
        _: &SkiaSharedContext,
        _: Arc<dyn raw_window_handle::HasWindowHandle + Send + Sync>,
        _: Arc<dyn raw_window_handle::HasDisplayHandle + Send + Sync>,
        _: PhysicalSize,
        _: Option<RequestedGraphicsAPI>,
    ) -> Result<Self, PlatformError> {
        unreachable!()
    }
    fn name(&self) -> &'static str {
        "ui-preview-raster"
    }
    fn render(
        &self,
        _: &Window,
        _: PhysicalSize,
        callback: &dyn Fn(
            &skia_safe::Canvas,
            Option<&mut skia_safe::gpu::DirectContext>,
            u8,
        ) -> Option<DirtyRegion>,
        _: &RefCell<Option<Box<dyn FnMut()>>>,
    ) -> Result<DrawOutcome, PlatformError> {
        callback(self.0.borrow_mut().canvas(), None, 0);
        Ok(DrawOutcome::Success)
    }
    fn resize_event(&self, _: PhysicalSize) -> Result<(), PlatformError> {
        Ok(())
    }
    fn bits_per_pixel(&self) -> Result<u8, PlatformError> {
        Ok(32)
    }
    fn use_partial_rendering(&self) -> bool {
        false
    }
}

struct SkiaHeadlessAdapter {
    window: Window,
    renderer: SkiaRenderer,
    size: Cell<PhysicalSize>,
    scale: f32,
    surface: Rc<RefCell<skia_safe::Surface>>,
}

impl SkiaHeadlessAdapter {
    fn new(logical_w: u32, logical_h: u32, scale: f32) -> Rc<Self> {
        let phys_w = (logical_w as f32 * scale).round() as u32;
        let phys_h = (logical_h as f32 * scale).round() as u32;
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let surface = Rc::new(RefCell::new(
                skia_safe::surfaces::raster_n32_premul((phys_w as i32, phys_h as i32))
                    .expect("create Skia raster surface"),
            ));
            Self {
                window: Window::new(weak.clone()),
                renderer: SkiaRenderer::new_with_surface(
                    &SkiaSharedContext::default(),
                    Box::new(RasterSurface(surface.clone())),
                ),
                size: Cell::new(PhysicalSize::new(phys_w, phys_h)),
                scale,
                surface,
            }
        })
    }

    fn init_viewport(&self) {
        let phys = self.size.get();
        self.window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: self.scale,
        });
        self.window.dispatch_event(WindowEvent::Resized {
            size: LogicalSize::new(
                phys.width as f32 / self.scale,
                phys.height as f32 / self.scale,
            ),
        });
    }

    fn render_rgba(&self) -> (u32, u32, Vec<u8>) {
        let phys = self.size.get();
        let w = phys.width;
        let h = phys.height;
        let _ = self.renderer.render().expect("Skia render");
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        let info = skia_safe::ImageInfo::new(
            (w as i32, h as i32),
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Unpremul,
            None,
        );
        assert!(
            self.surface
                .borrow_mut()
                .read_pixels(&info, &mut rgba, (w * 4) as usize, (0, 0)),
            "read Skia raster pixels"
        );
        (w, h, rgba)
    }
}

impl WindowAdapter for SkiaHeadlessAdapter {
    fn window(&self) -> &Window {
        &self.window
    }
    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
    fn size(&self) -> PhysicalSize {
        self.size.get()
    }
    fn set_size(&self, size: WindowSize) {
        let phys = size.to_physical(self.scale);
        if phys != self.size.get() && phys.width > 0 && phys.height > 0 {
            self.size.set(phys);
            *self.surface.borrow_mut() =
                skia_safe::surfaces::raster_n32_premul((phys.width as i32, phys.height as i32))
                    .expect("resize Skia surface");
        }
        self.window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(self.scale),
        });
    }
    fn request_redraw(&self) {}
}

struct PreviewPlatform(Rc<SkiaHeadlessAdapter>);

impl Platform for PreviewPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// Generate a rich portrait screenshot-like RGBA image (9:19.5 aspect) so
/// `image-fit: cover` and rounded-corner clipping are immediately obvious.
fn portrait_photo(w: u32, h: u32, hue_shift: u8) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let data = buf.make_mut_slice();
    for y in 0..h {
        for x in 0..w {
            let fy = y as f32 / h as f32;
            let fx = x as f32 / w as f32;
            let cx = fx - 0.5;
            let cy = fy - 0.45;
            let dist = (cx * cx + cy * cy).sqrt();
            let ring = if (dist - 0.24).abs() < 0.03 { 95 } else { 0 };
            let grid = if x % 24 == 0 || y % 24 == 0 { 22 } else { 0 };
            let r = ((50.0 + 180.0 * fx) as u16 + hue_shift as u16 + ring + grid).min(255) as u8;
            let g = ((40.0 + 170.0 * (1.0 - fy)) as u16 + ring + grid).min(255) as u8;
            let b = ((165.0 + 80.0 * fy) as u16 + ring).min(255) as u8;
            data[(y * w + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buf)
}

/// Generate a rich landscape sunset photo (16:10 aspect).
fn landscape_photo(w: u32, h: u32, warm: bool) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let data = buf.make_mut_slice();
    for y in 0..h {
        for x in 0..w {
            let fy = y as f32 / h as f32;
            let fx = x as f32 / w as f32;
            let horizon = 0.58 + 0.06 * (fx * 9.0).sin();
            let (r, g, b) = if fy < horizon {
                if warm {
                    (
                        (235.0 - 70.0 * fy) as u8,
                        (110.0 + 90.0 * fy) as u8,
                        (90.0 + 120.0 * (1.0 - fy)) as u8,
                    )
                } else {
                    (
                        (45.0 + 60.0 * fx) as u8,
                        (130.0 + 85.0 * fy) as u8,
                        (210.0 + 40.0 * (1.0 - fy)) as u8,
                    )
                }
            } else {
                let wave = (((x as f32 * 0.08).sin() + 1.0) * 18.0) as u8;
                (
                    28u8.saturating_add(wave),
                    62u8.saturating_add(wave),
                    88u8.saturating_add(wave),
                )
            };
            data[(y * w + x) as usize] = Rgba8Pixel::new(r, g, b, 255);
        }
    }
    Image::from_rgba8(buf)
}

fn photo_item(id: &str, name: &str, img: Image) -> PendingAttachmentData {
    PendingAttachmentData {
        id: id.into(),
        filename: name.into(),
        size_display: "1.4 MB".into(),
        category: "image".into(),
        has_thumbnail: true,
        thumbnail: img,
        is_ready: true,
    }
}

fn file_item(id: &str, name: &str, cat: &str) -> PendingAttachmentData {
    PendingAttachmentData {
        id: id.into(),
        filename: name.into(),
        size_display: "420 KB".into(),
        category: cat.into(),
        has_thumbnail: false,
        thumbnail: Image::default(),
        is_ready: true,
    }
}

fn wire_text_format(w: &ComposerPreview) {
    w.global::<TextFormat>().on_byte_length(|s| s.len() as i32);
    w.global::<TextFormat>()
        .on_replace(|base, rep, start, end| {
            let mut s = base.to_string();
            let a = (start.max(0) as usize).min(s.len());
            let b = (end.max(0) as usize).min(s.len());
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            s.replace_range(lo..hi, &rep);
            s.into()
        });
}

#[cfg(feature = "live")]
fn run_live() {
    let w = ComposerPreview::new().expect("create live ComposerPreview");
    wire_text_format(&w);
    w.global::<Appearance>().set_prefer_reduce_motion(false);
    w.global::<Appearance>().set_prefer_glass_effects(true);
    w.global::<Appearance>()
        .set_backdrop_effects_available(true);
    w.global::<Appearance>().set_theme("dark".into());
    w.set_show_controls(true);
    w.set_mobile(true);
    w.window().set_size(LogicalSize::new(411.0, 624.0));

    let photos = Rc::new(vec![
        portrait_photo(180, 390, 0),
        landscape_photo(320, 200, true),
        portrait_photo(180, 390, 90),
        landscape_photo(320, 200, false),
        portrait_photo(180, 390, 160),
    ]);
    w.set_backdrop_photo(photos[1].clone());

    let model = Rc::new(VecModel::from(vec![
        photo_item("p1", "screenshot_s9.png", photos[0].clone()),
        photo_item("p2", "sunset_view.jpg", photos[1].clone()),
    ]));
    w.set_pending_attachments(ModelRc::from(model.clone()));
    w.set_text("Line one of caption\nLine two stays visible\nLine three never cut".into());

    let next_id = Rc::new(Cell::new(3usize));
    {
        let model = model.clone();
        let photos = photos.clone();
        let next_id = next_id.clone();
        w.on_add_photo(move || {
            let n = next_id.get();
            next_id.set(n + 1);
            let img = photos[n % photos.len()].clone();
            model.push(photo_item(&format!("p{n}"), &format!("photo_{n}.png"), img));
        });
    }
    {
        let model = model.clone();
        let next_id = next_id.clone();
        w.on_add_file(move || {
            let n = next_id.get();
            next_id.set(n + 1);
            model.push(file_item(
                &format!("f{n}"),
                &format!("architecture-v63-{n}.pdf"),
                "document",
            ));
        });
    }
    {
        let model = model.clone();
        w.on_remove_attachment(move |id| {
            let id = id.as_str();
            for i in 0..model.row_count() {
                if let Some(row) = model.row_data(i)
                    && row.id.as_str() == id
                {
                    model.remove(i);
                    break;
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_toggle_theme(move || {
            if let Some(w) = weak.upgrade() {
                let dark = w.global::<Appearance>().get_dark();
                w.global::<Appearance>().set_theme(if dark {
                    "light".into()
                } else {
                    "dark".into()
                });
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_toggle_mobile(move || {
            if let Some(w) = weak.upgrade() {
                let mobile = !w.get_mobile();
                w.set_mobile(mobile);
                w.window()
                    .set_size(LogicalSize::new(if mobile { 411.0 } else { 760.0 }, 624.0));
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_toggle_reply(move || {
            if let Some(w) = weak.upgrade() {
                let next = !w.get_is_replying();
                w.set_is_replying(next);
                if next {
                    w.set_is_editing(false);
                    w.set_edit_message_id("".into());
                    w.set_reply_to_sender("Alex S25".into());
                    w.set_reply_to_preview("Can you verify the glass row spacing?".into());
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_toggle_edit(move || {
            if let Some(w) = weak.upgrade() {
                let next = !w.get_is_editing();
                w.set_is_editing(next);
                w.set_edit_message_id(if next { "msg-42".into() } else { "".into() });
                if next {
                    w.set_is_replying(false);
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        w.on_load_multiline(move || {
            if let Some(w) = weak.upgrade() {
                w.set_text(
                    "Line one of caption\nLine two stays visible\nLine three never cut".into(),
                );
            }
        });
    }
    {
        let weak = w.as_weak();
        let model = model.clone();
        w.on_clear_all(move || {
            model.set_vec(Vec::new());
            if let Some(w) = weak.upgrade() {
                w.set_text("".into());
                w.set_is_replying(false);
                w.set_is_editing(false);
                w.set_edit_message_id("".into());
            }
        });
    }
    {
        let weak = w.as_weak();
        let model = model.clone();
        w.on_send_message(move |msg| {
            let summary = if msg.is_empty() {
                format!("Sent {} attachment(s)", model.row_count())
            } else {
                msg.to_string()
            };
            model.set_vec(Vec::new());
            if let Some(w) = weak.upgrade() {
                w.set_last_sent(summary.into());
                w.set_is_replying(false);
            }
            true
        });
    }

    w.run().expect("run live ComposerPreview window");
}

fn run_headless(out_dir: PathBuf) {
    std::fs::create_dir_all(&out_dir).expect("create output dir");

    // Exact S9+ phone chat viewport with IME open (411x548 logical @ 2x = 822x1096 crisp PNG).
    let (lw, lh, scale) = (411u32, 548u32, 2.0f32);
    let adapter = SkiaHeadlessAdapter::new(lw, lh, scale);
    slint::platform::set_platform(Box::new(PreviewPlatform(adapter.clone())))
        .expect("set Skia preview platform");

    let w = ComposerPreview::new().expect("create ComposerPreview");
    wire_text_format(&w);
    // Reduce motion so lift/reveal settle immediately to exact final geometry.
    w.global::<Appearance>().set_prefer_reduce_motion(true);
    w.global::<Appearance>().set_prefer_glass_effects(true);
    w.global::<Appearance>()
        .set_backdrop_effects_available(true);

    let img_portrait_a = portrait_photo(180, 390, 0);
    let img_landscape_a = landscape_photo(320, 200, true);
    let img_portrait_b = portrait_photo(180, 390, 90);
    let img_landscape_b = landscape_photo(320, 200, false);
    let img_portrait_c = portrait_photo(180, 390, 160);
    w.set_backdrop_photo(img_landscape_a.clone());

    w.show().expect("show");
    adapter.init_viewport();

    struct Case<'a> {
        name: &'a str,
        dark: bool,
        text: &'a str,
        attachments: Vec<PendingAttachmentData>,
        reply: Option<(&'a str, &'a str)>,
        editing: bool,
    }

    let cases = vec![
        Case {
            name: "01-dark-resting",
            dark: true,
            text: "",
            attachments: vec![],
            reply: None,
            editing: false,
        },
        Case {
            name: "02-dark-typing",
            dark: true,
            text: "Single line draft with lifted glass orbs",
            attachments: vec![],
            reply: None,
            editing: false,
        },
        Case {
            name: "03-dark-2photos-3lines",
            dark: true,
            text: "hfjfjfjfhfhf\nhdhfjfjfh\nhfhfhfjf",
            attachments: vec![
                photo_item("p1", "screenshot_s9.png", img_portrait_a.clone()),
                photo_item("p2", "sunset_view.jpg", img_landscape_a.clone()),
            ],
            reply: None,
            editing: false,
        },
        Case {
            name: "04-light-2photos-3lines",
            dark: false,
            text: "Line one of caption\nLine two stays visible\nLine three never cut",
            attachments: vec![
                photo_item("p1", "screenshot_s9.png", img_portrait_a.clone()),
                photo_item("p2", "sunset_view.jpg", img_landscape_a.clone()),
            ],
            reply: None,
            editing: false,
        },
        Case {
            name: "05-dark-5photos-overflow",
            dark: true,
            text: "Five photos scrolling smoothly across the strip\nSecond line uncut",
            attachments: vec![
                photo_item("p1", "one.png", img_portrait_a.clone()),
                photo_item("p2", "two.jpg", img_landscape_a.clone()),
                photo_item("p3", "three.png", img_portrait_b.clone()),
                photo_item("p4", "four.jpg", img_landscape_b.clone()),
                photo_item("p5", "five.png", img_portrait_c.clone()),
            ],
            reply: None,
            editing: false,
        },
        Case {
            name: "06-dark-reply-3lines",
            dark: true,
            text: "Replying with three lines\nSecond line clear\nThird line clear",
            attachments: vec![],
            reply: Some(("Alex S25", "Can you verify the glass row spacing?")),
            editing: false,
        },
        Case {
            name: "07-dark-edit-3lines",
            dark: true,
            text: "Editing message line 1\nEditing message line 2\nEditing message line 3",
            attachments: vec![],
            reply: None,
            editing: true,
        },
        Case {
            name: "08-dark-photo-file-reply",
            dark: true,
            text: "Photo + PDF + Reply + two lines\nAll rows clearly separated",
            attachments: vec![
                photo_item("p1", "shot.png", img_portrait_a.clone()),
                file_item("f1", "architecture-spec-v63.pdf", "document"),
            ],
            reply: Some(("Alex S25", "Send the spec and screenshot together")),
            editing: false,
        },
    ];

    let mut tiles: Vec<(u32, u32, Vec<u8>)> = Vec::with_capacity(cases.len());

    for c in cases {
        w.global::<Appearance>().set_theme(if c.dark {
            "dark".into()
        } else {
            "light".into()
        });
        w.set_text(c.text.into());
        w.set_pending_attachments(ModelRc::new(VecModel::from(c.attachments)));
        if let Some((sender, preview)) = c.reply {
            w.set_is_replying(true);
            w.set_reply_to_sender(sender.into());
            w.set_reply_to_preview(preview.into());
        } else {
            w.set_is_replying(false);
            w.set_reply_to_sender("".into());
            w.set_reply_to_preview("".into());
        }
        w.set_is_editing(c.editing);
        w.set_edit_message_id(if c.editing {
            "msg-42".into()
        } else {
            "".into()
        });

        // Pump layout + change trackers so Slint settles sizes cleanly.
        for _ in 0..3 {
            i_slint_core::properties::ChangeTracker::run_change_handlers();
            slint::platform::update_timers_and_animations();
            let _ = adapter.render_rgba();
        }
        let (pw, ph, rgba) = adapter.render_rgba();
        let path = out_dir.join(format!("{}.png", c.name));
        image::save_buffer(&path, &rgba, pw, ph, image::ColorType::Rgba8).expect("save png");
        println!("rendered {}", path.display());
        tiles.push((pw, ph, rgba));
    }

    // Stitch a 4x2 contact sheet for single-glance visual review.
    let cols = 4u32;
    let rows = 2u32;
    let pad = 20u32;
    let (tw, th) = (tiles[0].0, tiles[0].1);
    let sw = cols * tw + (cols + 1) * pad;
    let sh = rows * th + (rows + 1) * pad;
    let mut sheet = vec![24u8; (sw * sh * 4) as usize];
    for px in sheet.chunks_exact_mut(4) {
        px[3] = 255;
    }
    for (idx, (w, h, data)) in tiles.iter().enumerate() {
        let col = (idx as u32) % cols;
        let row = (idx as u32) / cols;
        let ox = pad + col * (tw + pad);
        let oy = pad + row * (th + pad);
        for y in 0..*h {
            let src_start = (y * *w * 4) as usize;
            let dst_start = (((oy + y) * sw + ox) * 4) as usize;
            sheet[dst_start..dst_start + (*w * 4) as usize]
                .copy_from_slice(&data[src_start..src_start + (*w * 4) as usize]);
        }
    }
    let sheet_path = out_dir.join("sheet.png");
    image::save_buffer(&sheet_path, &sheet, sw, sh, image::ColorType::Rgba8).expect("save sheet");
    println!("rendered {}", sheet_path.display());
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--live") {
        #[cfg(feature = "live")]
        {
            run_live();
            return;
        }
        #[cfg(not(feature = "live"))]
        {
            eprintln!("Build with `--features live` to open the interactive desktop window.");
            std::process::exit(2);
        }
    }
    let out_dir = args
        .into_iter()
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/chatter-ui-preview"));
    run_headless(out_dir);
}
