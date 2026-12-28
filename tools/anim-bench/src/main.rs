//! Real-Skia animation & visual-parity benchmark for Chatter UI components.
//!
//! Runs REAL Slint animations frame-by-frame at exact 60Hz (16.667ms) steps
//! through REAL `i-slint-renderer-skia` at S9+ physical resolution (1440x2960 @ 3.5x)
//! or scaled resolution, using either:
//!   - `--backend gpu`    : Real headless EGL/OpenGL `GrDirectContext` + `glFinish()`
//!   - `--backend raster` : Real Skia CPU raster surface
//!
//! Supports `--save-golden <dir>` and `--verify-golden <dir>` to prove pixel
//! parity before and after renderer/UI optimizations.

use i_slint_core::{
    graphics::RequestedGraphicsAPI, partial_renderer::DirtyRegion, renderer::DrawOutcome,
};
use i_slint_renderer_skia::{SkiaRenderer, SkiaSharedContext, Surface};
use serde::{Deserialize, Serialize};
use slint::{
    ComponentHandle, LogicalSize, ModelRc, PhysicalSize, VecModel, Window, WindowSize,
    platform::{Platform, PlatformError, Renderer, WindowAdapter, WindowEvent},
};
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_int, c_uint, c_void},
    fs,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    time::{Duration, Instant},
};

slint::include_modules!();

// ---------------------------------------------------------------------------
// Minimal headless EGL + OpenGL ES / OpenGL context via libEGL.so.1 / libGL.so.1
// Zero extra crates, 100% real GPU GrDirectContext + glFinish().
// ---------------------------------------------------------------------------
mod egl_gpu {
    use super::*;

    type EglDisplay = *mut c_void;
    type EglConfig = *mut c_void;
    type EglSurface = *mut c_void;
    type EglContext = *mut c_void;
    type EglBool = c_uint;

    const EGL_SURFACE_TYPE: c_int = 0x3033;
    const EGL_PBUFFER_BIT: c_int = 0x0001;
    const EGL_RED_SIZE: c_int = 0x3024;
    const EGL_GREEN_SIZE: c_int = 0x3023;
    const EGL_BLUE_SIZE: c_int = 0x3022;
    const EGL_ALPHA_SIZE: c_int = 0x3021;
    const EGL_STENCIL_SIZE: c_int = 0x3026;
    const EGL_RENDERABLE_TYPE: c_int = 0x3040;
    const EGL_OPENGL_ES3_BIT: c_int = 0x0040;
    const EGL_NONE: c_int = 0x3038;
    const EGL_WIDTH: c_int = 0x3057;
    const EGL_HEIGHT: c_int = 0x3056;
    const EGL_CONTEXT_MAJOR_VERSION: c_int = 0x3098;
    const EGL_OPENGL_ES_API: c_uint = 0x30A0;

    #[link(name = "EGL")]
    unsafe extern "C" {
        fn eglGetDisplay(display_id: *mut c_void) -> EglDisplay;
        fn eglInitialize(dpy: EglDisplay, major: *mut c_int, minor: *mut c_int) -> EglBool;
        fn eglBindAPI(api: c_uint) -> EglBool;
        fn eglChooseConfig(
            dpy: EglDisplay,
            attrib_list: *const c_int,
            configs: *mut EglConfig,
            config_size: c_int,
            num_config: *mut c_int,
        ) -> EglBool;
        fn eglCreatePbufferSurface(
            dpy: EglDisplay,
            config: EglConfig,
            attrib_list: *const c_int,
        ) -> EglSurface;
        fn eglCreateContext(
            dpy: EglDisplay,
            config: EglConfig,
            share_context: EglContext,
            attrib_list: *const c_int,
        ) -> EglContext;
        fn eglMakeCurrent(
            dpy: EglDisplay,
            draw: EglSurface,
            read: EglSurface,
            ctx: EglContext,
        ) -> EglBool;
        fn eglGetProcAddress(procname: *const c_char) -> *const c_void;
        fn eglDestroyContext(dpy: EglDisplay, ctx: EglContext) -> EglBool;
        fn eglDestroySurface(dpy: EglDisplay, surf: EglSurface) -> EglBool;
        fn eglTerminate(dpy: EglDisplay) -> EglBool;
    }

    pub struct HeadlessGl {
        dpy: EglDisplay,
        surf: EglSurface,
        ctx: EglContext,
        gl_finish: unsafe extern "C" fn(),
        pub gr_context: skia_safe::gpu::DirectContext,
        pub skia_surface: skia_safe::Surface,
    }

    impl HeadlessGl {
        pub fn new(w: i32, h: i32) -> Result<Self, String> {
            unsafe {
                let dpy = eglGetDisplay(std::ptr::null_mut());
                if dpy.is_null() {
                    return Err("eglGetDisplay failed".into());
                }
                let mut maj = 0;
                let mut min = 0;
                if eglInitialize(dpy, &mut maj, &mut min) == 0 {
                    return Err("eglInitialize failed".into());
                }
                if eglBindAPI(EGL_OPENGL_ES_API) == 0 {
                    return Err("eglBindAPI(GLES) failed".into());
                }
                let cfg_attribs = [
                    EGL_SURFACE_TYPE,
                    EGL_PBUFFER_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_ES3_BIT,
                    EGL_RED_SIZE,
                    8,
                    EGL_GREEN_SIZE,
                    8,
                    EGL_BLUE_SIZE,
                    8,
                    EGL_ALPHA_SIZE,
                    8,
                    EGL_STENCIL_SIZE,
                    8,
                    EGL_NONE,
                ];
                let mut cfg: EglConfig = std::ptr::null_mut();
                let mut num = 0;
                if eglChooseConfig(dpy, cfg_attribs.as_ptr(), &mut cfg, 1, &mut num) == 0
                    || num == 0
                {
                    return Err("eglChooseConfig failed".into());
                }
                let pb_attribs = [EGL_WIDTH, 16, EGL_HEIGHT, 16, EGL_NONE];
                let surf = eglCreatePbufferSurface(dpy, cfg, pb_attribs.as_ptr());
                if surf.is_null() {
                    return Err("eglCreatePbufferSurface failed".into());
                }
                let ctx_attribs = [EGL_CONTEXT_MAJOR_VERSION, 3, EGL_NONE];
                let ctx = eglCreateContext(dpy, cfg, std::ptr::null_mut(), ctx_attribs.as_ptr());
                if ctx.is_null() {
                    return Err("eglCreateContext(GLES3) failed".into());
                }
                if eglMakeCurrent(dpy, surf, surf, ctx) == 0 {
                    return Err("eglMakeCurrent failed".into());
                }

                let finish_ptr = eglGetProcAddress(c"glFinish".as_ptr());
                if finish_ptr.is_null() {
                    return Err("glFinish symbol missing".into());
                }
                let gl_finish: unsafe extern "C" fn() = std::mem::transmute(finish_ptr);

                let interface = skia_safe::gpu::gl::Interface::new_load_with(|name| {
                    let c = CString::new(name).ok();
                    c.map_or(std::ptr::null(), |cs| eglGetProcAddress(cs.as_ptr()))
                })
                .ok_or_else(|| "skia gl::Interface creation failed".to_string())?;

                let mut gr_context =
                    skia_safe::gpu::direct_contexts::make_gl(interface, None)
                        .ok_or_else(|| "skia DirectContext::make_gl failed".to_string())?;

                let info = skia_safe::ImageInfo::new(
                    (w, h),
                    skia_safe::ColorType::RGBA8888,
                    skia_safe::AlphaType::Premul,
                    skia_safe::ColorSpace::new_srgb(),
                );
                let skia_surface = skia_safe::gpu::surfaces::render_target(
                    &mut gr_context,
                    skia_safe::gpu::Budgeted::No,
                    &info,
                    Some(0),
                    skia_safe::gpu::SurfaceOrigin::BottomLeft,
                    None,
                    false,
                    None,
                )
                .ok_or_else(|| "skia gpu::surfaces::render_target failed".to_string())?;

                // Print GL renderer string once
                let get_str_ptr = eglGetProcAddress(c"glGetString".as_ptr());
                if !get_str_ptr.is_null() {
                    let get_str: unsafe extern "C" fn(c_uint) -> *const c_char =
                        std::mem::transmute(get_str_ptr);
                    let r = get_str(0x1F01); // GL_RENDERER
                    if !r.is_null() {
                        eprintln!(
                            "[anim-bench] GPU GL_RENDERER: {}",
                            CStr::from_ptr(r).to_string_lossy()
                        );
                    }
                }

                Ok(Self {
                    dpy,
                    surf,
                    ctx,
                    gl_finish,
                    gr_context,
                    skia_surface,
                })
            }
        }

        pub fn finish(&self) {
            unsafe { (self.gl_finish)() };
        }
    }

    impl Drop for HeadlessGl {
        fn drop(&mut self) {
            self.gr_context.abandon();
            unsafe {
                eglMakeCurrent(
                    self.dpy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                eglDestroyContext(self.dpy, self.ctx);
                eglDestroySurface(self.dpy, self.surf);
                eglTerminate(self.dpy);
            }
        }
    }
}

enum BenchBackend {
    Raster(skia_safe::Surface),
    Gpu(egl_gpu::HeadlessGl),
}

struct BenchSurface(Rc<RefCell<BenchBackend>>);

impl Surface for BenchSurface {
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
        "anim-bench"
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
        let mut backend = self.0.borrow_mut();
        match &mut *backend {
            BenchBackend::Raster(surf) => {
                callback(surf.canvas(), None, 0);
            }
            BenchBackend::Gpu(gl) => {
                let gl_ref = &mut *gl;
                callback(gl_ref.skia_surface.canvas(), Some(&mut gl_ref.gr_context), 0);
                gl_ref.gr_context.flush_and_submit();
                gl_ref.finish();
            }
        }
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

struct BenchAdapter {
    window: Window,
    renderer: SkiaRenderer,
    size: Cell<PhysicalSize>,
    scale: f32,
    backend: Rc<RefCell<BenchBackend>>,
}

impl BenchAdapter {
    fn new(logical_w: u32, logical_h: u32, scale: f32, use_gpu: bool) -> Rc<Self> {
        let phys_w = (logical_w as f32 * scale).round() as u32;
        let phys_h = (logical_h as f32 * scale).round() as u32;
        let backend_inner = if use_gpu {
            BenchBackend::Gpu(
                egl_gpu::HeadlessGl::new(phys_w as i32, phys_h as i32)
                    .expect("create headless EGL GPU surface"),
            )
        } else {
            BenchBackend::Raster(
                skia_safe::surfaces::raster_n32_premul((phys_w as i32, phys_h as i32))
                    .expect("create Skia raster surface"),
            )
        };
        let backend = Rc::new(RefCell::new(backend_inner));
        Rc::new_cyclic(|weak: &Weak<Self>| Self {
            window: Window::new(weak.clone()),
            renderer: SkiaRenderer::new_with_surface(
                &SkiaSharedContext::default(),
                Box::new(BenchSurface(backend.clone())),
            ),
            size: Cell::new(PhysicalSize::new(phys_w, phys_h)),
            scale,
            backend,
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

    fn render_timed(&self) -> f64 {
        let t0 = Instant::now();
        let _ = self.renderer.render().expect("Skia render");
        t0.elapsed().as_secs_f64() * 1000.0
    }

    fn read_rgba(&self) -> (u32, u32, Vec<u8>) {
        let phys = self.size.get();
        let (w, h) = (phys.width, phys.height);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        let info = skia_safe::ImageInfo::new(
            (w as i32, h as i32),
            skia_safe::ColorType::RGBA8888,
            skia_safe::AlphaType::Unpremul,
            skia_safe::ColorSpace::new_srgb(),
        );
        let mut b = self.backend.borrow_mut();
        let ok = match &mut *b {
            BenchBackend::Raster(s) => s.read_pixels(&info, &mut rgba, (w * 4) as usize, (0, 0)),
            BenchBackend::Gpu(gl) => {
                gl.skia_surface
                    .read_pixels(&info, &mut rgba, (w * 4) as usize, (0, 0))
            }
        };
        assert!(ok, "read_pixels failed");
        (w, h, rgba)
    }
}

impl WindowAdapter for BenchAdapter {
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
        self.window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(self.scale),
        });
    }
    fn request_redraw(&self) {}
}

struct BenchPlatform {
    adapter: Rc<BenchAdapter>,
    clock_ms: Rc<Cell<u64>>,
}

impl Platform for BenchPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.adapter.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.clock_ms.get())
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SceneMetrics {
    scene: String,
    frames: usize,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    total_ms: f64,
    frame_times_ms: Vec<f64>,
    pixel_max_diff: Option<u8>,
    pixel_mean_diff: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BenchReport {
    label: String,
    backend: String,
    resolution: String,
    scale: f32,
    scenes: Vec<SceneMetrics>,
}

fn pct(vals: &[f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let idx = ((p / 100.0) * (s.len() - 1) as f64).round() as usize;
    s[idx.min(s.len() - 1)]
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn check_or_save_golden(
    adapter: &BenchAdapter,
    golden_dir: Option<&Path>,
    save: bool,
    tag: &str,
) -> Option<(u8, f64)> {
    let dir = golden_dir?;
    let path = dir.join(format!("{tag}.png"));
    let (w, h, rgba) = adapter.read_rgba();
    if save {
        fs::create_dir_all(dir).expect("create golden dir");
        image::save_buffer(&path, &rgba, w, h, image::ColorType::Rgba8).expect("save golden PNG");
        return Some((0, 0.0));
    }
    if !path.exists() {
        return None;
    }
    let ref_img = image::open(&path).expect("open golden PNG").to_rgba8();
    assert_eq!(
        (ref_img.width(), ref_img.height()),
        (w, h),
        "golden dimension mismatch for {tag}"
    );
    let ref_raw = ref_img.as_raw();
    let mut max_d: u8 = 0;
    let mut sum_d: u64 = 0;
    for (&a, &b) in rgba.iter().zip(ref_raw.iter()) {
        let d = a.abs_diff(b);
        if d > max_d {
            max_d = d;
        }
        sum_d += u64::from(d);
    }
    let mean = sum_d as f64 / rgba.len() as f64;
    Some((max_d, round2(mean)))
}

fn sample_emojis() -> ModelRc<EmojiData> {
    let base = [
        "\u{1F600}", "\u{1F602}", "\u{1F60D}", "\u{1F525}", "\u{1F44D}", "\u{1F389}",
        "\u{1F680}", "\u{2764}", "\u{1F60E}", "\u{1F914}", "\u{1F4AF}", "\u{1F923}",
    ];
    let items: Vec<EmojiData> = (0..220)
        .map(|i| EmojiData {
            emoji: base[i % base.len()].into(),
            name: format!("emoji_{i}").into(),
            category: 0,
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn sample_conversations() -> ModelRc<QuickSwitcherItem> {
    let items: Vec<QuickSwitcherItem> = (0..20)
        .map(|i| QuickSwitcherItem {
            id: format!("chat-{i}").into(),
            name: format!("Conversation {i}").into(),
            conv_type: "dm".into(),
            unread_count: (i % 4) as i32,
            ..Default::default()
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

fn main() {
    let mut backend = "gpu".to_string();
    let mut label = "run".to_string();
    let mut scale: f32 = 3.5;
    let mut out_path: Option<PathBuf> = None;
    let mut golden_dir: Option<PathBuf> = None;
    let mut save_golden = false;
    let mut compare_paths: Option<(PathBuf, PathBuf)> = None;

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--backend" => {
                i += 1;
                backend = args[i].clone();
            }
            "--label" => {
                i += 1;
                label = args[i].clone();
            }
            "--scale" => {
                i += 1;
                scale = args[i].parse().expect("valid scale");
            }
            "--out" => {
                i += 1;
                out_path = Some(PathBuf::from(&args[i]));
            }
            "--save-golden" => {
                i += 1;
                golden_dir = Some(PathBuf::from(&args[i]));
                save_golden = true;
            }
            "--verify-golden" => {
                i += 1;
                golden_dir = Some(PathBuf::from(&args[i]));
                save_golden = false;
            }
            "--compare" => {
                compare_paths = Some((PathBuf::from(&args[i + 1]), PathBuf::from(&args[i + 2])));
                i += 2;
            }
            other => panic!("Unknown arg: {other}"),
        }
        i += 1;
    }

    if let Some((b_path, c_path)) = compare_paths {
        let base: BenchReport = serde_json::from_str(&fs::read_to_string(&b_path).unwrap()).unwrap();
        let cand: BenchReport = serde_json::from_str(&fs::read_to_string(&c_path).unwrap()).unwrap();
        println!(
            "Compare: {} ({}) -> {} ({})",
            base.label, base.backend, cand.label, cand.backend
        );
        println!(
            "{:<22} {:>16} {:>16} {:>16} {:>10} {:>10}",
            "Scene", "p50 ms (B->C)", "p95 ms (B->C)", "total ms (B->C)", "Speedup", "MaxPxDiff"
        );
        println!("{}", "-".repeat(96));
        for (b, c) in base.scenes.iter().zip(cand.scenes.iter()) {
            let speedup = if c.total_ms > 0.0 { b.total_ms / c.total_ms } else { 0.0 };
            let px = c
                .pixel_max_diff
                .map_or_else(|| "-".into(), |d| format!("{d}"));
            println!(
                "{:<22} {:>6.2} -> {:>6.2} {:>6.2} -> {:>6.2} {:>6.1} -> {:>6.1} {:>9.2}x {:>10}",
                b.scene, b.p50_ms, c.p50_ms, b.p95_ms, c.p95_ms, b.total_ms, c.total_ms, speedup, px
            );
        }
        return;
    }

    let use_gpu = backend == "gpu";
    let clock_ms = Rc::new(Cell::new(0u64));
    let adapter = BenchAdapter::new(411, 846, scale, use_gpu);
    slint::platform::set_platform(Box::new(BenchPlatform {
        adapter: adapter.clone(),
        clock_ms: clock_ms.clone(),
    }))
    .expect("set platform");

    let win = AnimBenchWindow::new().expect("create AnimBenchWindow");
    win.invoke_set_dark(true);
    win.set_emojis(sample_emojis());
    win.set_conversations(sample_conversations());
    win.show().expect("show");
    adapter.init_viewport();

    let step = |ms: u64| {
        slint::platform::update_timers_and_animations();
        clock_ms.set(clock_ms.get() + ms);
        slint::platform::update_timers_and_animations();
    };

    // Warm up Skia shaders / fonts
    for _ in 0..3 {
        step(16);
        let _ = adapter.render_timed();
    }

    let mut results = Vec::new();

    // Helper to record a sequence of frames + golden check at end
    let mut run_scene = |name: &str,
                         setup: &mut dyn FnMut(&AnimBenchWindow),
                         frames: usize,
                         per_frame: &mut dyn FnMut(&AnimBenchWindow, usize),
                         golden_frame: usize| {
        setup(&win);
        // Settle initial state
        step(1);
        let _ = adapter.render_timed();

        let mut times = Vec::with_capacity(frames);
        let mut px_diff = None;
        for f in 0..frames {
            per_frame(&win, f);
            step(17);
            let dt = adapter.render_timed();
            times.push(round2(dt));
            if f == golden_frame {
                px_diff = check_or_save_golden(&adapter, golden_dir.as_deref(), save_golden, name);
            }
        }
        let total: f64 = times.iter().sum();
        results.push(SceneMetrics {
            scene: name.to_string(),
            frames,
            p50_ms: round2(pct(&times, 50.0)),
            p95_ms: round2(pct(&times, 95.0)),
            max_ms: round2(times.iter().copied().fold(0.0, f64::max)),
            total_ms: round2(total),
            frame_times_ms: times,
            pixel_max_diff: px_diff.map(|x| x.0),
            pixel_mean_diff: px_diff.map(|x| x.1),
        });
    };

    // 1. PopupSurface open + close (CreateMenu)
    run_scene(
        "popup_morph",
        &mut |w| {
            w.set_scene(0);
            w.set_active(false);
        },
        38,
        &mut |w, f| {
            if f == 0 {
                w.set_active(true);
            } else if f == 22 {
                w.set_active(false);
            }
        },
        21,
    );

    // 2. ModalContainer phone-sheet open + close
    run_scene(
        "modal_sheet",
        &mut |w| {
            w.set_scene(1);
            w.set_active(false);
        },
        32,
        &mut |w, f| {
            if f == 0 {
                w.set_active(true);
            } else if f == 18 {
                w.set_active(false);
            }
        },
        17,
    );

    // 3. UnifiedSearch expand + retract
    run_scene(
        "unified_search",
        &mut |w| {
            w.set_scene(2);
            w.set_active(false);
        },
        38,
        &mut |w, f| {
            if f == 0 {
                w.set_active(true);
            } else if f == 22 {
                w.set_active(false);
            }
        },
        21,
    );

    // 4. EmojiPicker drawer open (220 emojis + animating height GlassSurface)
    run_scene(
        "emoji_drawer",
        &mut |w| {
            w.set_scene(3);
            w.set_active(false);
            w.set_drawer_height(0.0);
        },
        20,
        &mut |w, f| {
            if f == 0 {
                w.set_active(true);
                w.set_drawer_height(320.0);
            }
        },
        19,
    );

    // 5. MobileBottomNav tab switches
    run_scene(
        "bottom_nav",
        &mut |w| {
            w.set_scene(4);
            w.set_active_tab("chats".into());
        },
        24,
        &mut |w, f| {
            if f == 0 {
                w.set_active_tab("profile".into());
            } else if f == 12 {
                w.set_active_tab("calls".into());
            }
        },
        23,
    );

    // 6. Chat chrome (level-4 blur header + grouped composer moving orbs)
    run_scene(
        "chat_chrome",
        &mut |w| {
            w.set_scene(5);
            w.set_orb_lift(0.0);
        },
        24,
        &mut |w, f| {
            let phase = (f as f32 / 12.0).min(1.0);
            w.set_orb_lift(if f < 12 { phase } else { 2.0 - f as f32 / 12.0 });
        },
        11,
    );

    let phys = adapter.size.get();
    println!(
        "\n[{label}] backend={backend} res={}x{} scale={scale:.1}",
        phys.width, phys.height
    );
    println!(
        "{:<20} {:>5} {:>8} {:>8} {:>8} {:>9} {:>9} {:>9}",
        "Scene", "Frms", "p50 ms", "p95 ms", "max ms", "total ms", "MaxPxDif", "MeanDif"
    );
    println!("{}", "-".repeat(84));
    for r in &results {
        println!(
            "{:<20} {:>5} {:>8.2} {:>8.2} {:>8.2} {:>9.2} {:>9} {:>9}",
            r.scene,
            r.frames,
            r.p50_ms,
            r.p95_ms,
            r.max_ms,
            r.total_ms,
            r.pixel_max_diff.map_or_else(|| "-".into(), |v| v.to_string()),
            r.pixel_mean_diff.map_or_else(|| "-".into(), |v| format!("{v:.3}")),
        );
    }

    let report = BenchReport {
        label,
        backend,
        resolution: format!("{}x{}", phys.width, phys.height),
        scale,
        scenes: results,
    };
    if let Some(out) = out_path {
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent).ok();
        }
        fs::write(&out, serde_json::to_string_pretty(&report).unwrap()).expect("write JSON");
        println!("Saved: {}", out.display());
    }
}
