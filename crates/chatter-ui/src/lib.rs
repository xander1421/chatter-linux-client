//! Chatter Client Library
//!
//! Cross-platform client for Chatter secure messaging.
//! Supports Linux, Windows, macOS, and Android.

// Check the recursive client Send graph on mobile/mesh without unsafe impls.
#![recursion_limit = "256"]

use chatter_core::system::{antidebug_check, init_antidebug};
use tokio_util::sync::CancellationToken;

// Keep the public UI types at the crate root for app wiring and consumers.
// The generated component tree compiles once in its own dependency.
pub use chatter_ui_slint::*;

// UI modules (require Slint types)
pub mod bin_ui;

// Platform integration (JNI on Android, etc.)
pub mod platform;
mod redacted_log;
mod tor_stage_trace;

mod app_log;

/// Configure glibc malloc arenas and mmap/trim thresholds BEFORE spawning the
/// Tokio thread pool or initializing Skia/SQLCipher/WebRTC/GStreamer.
/// Covers both Rust and C/C++ glibc allocations on Linux desktop.
pub fn configure_allocator_for_desktop() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        const M_TRIM_THRESHOLD: core::ffi::c_int = -1;
        const M_MMAP_THRESHOLD: core::ffi::c_int = -3;
        const M_ARENA_MAX: core::ffi::c_int = -8;
        unsafe extern "C" {
            fn mallopt(param: core::ffi::c_int, value: core::ffi::c_int) -> core::ffi::c_int;
        }
        // SAFETY: `mallopt` is part of the stable Linux glibc ABI and is
        // called once at process startup before worker threads are spawned.
        unsafe {
            let _ = mallopt(M_ARENA_MAX, 2);
            let _ = mallopt(M_MMAP_THRESHOLD, 128 * 1024);
            let _ = mallopt(M_TRIM_THRESHOLD, 128 * 1024);
        }
    }
}

/// Ask glibc to return freed top-of-heap pages to the OS after large media
/// viewers, PDF previews, or GIF pickers drop their buffers.
pub fn trim_allocator_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> core::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is thread-safe and part of the Linux glibc ABI.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

#[cfg(feature = "desktop-gstreamer")]
fn is_nvcodec_feature_name(name: &str) -> bool {
    name == "nvcodec"
        || (name.starts_with("nv")
            && (name.ends_with("dec")
                || name.ends_with("enc")
                || name.contains("cuda")
                || name.contains("nvcodec")))
}

#[cfg(feature = "desktop-gstreamer")]
fn disable_nvcodec_features() {
    use gstreamer::prelude::*;
    if std::env::var_os("CHATTER_ALLOW_NVCODEC").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let registry = gstreamer::Registry::get();
    let mut disabled = 0usize;
    if let Some(plugin) = registry.find_plugin("nvcodec") {
        for feature in registry.features_by_plugin(&plugin.plugin_name()) {
            feature.set_rank(gstreamer::Rank::NONE);
            disabled += 1;
        }
    }
    for feature in registry.features(gstreamer::ElementFactory::static_type()) {
        if is_nvcodec_feature_name(feature.name().as_str())
            && feature.rank() != gstreamer::Rank::NONE
        {
            feature.set_rank(gstreamer::Rank::NONE);
            disabled += 1;
        }
    }
    if disabled > 0 {
        tracing::info!(
            disabled,
            "Disabled GStreamer nvcodec features (set CHATTER_ALLOW_NVCODEC=1 to opt in)"
        );
    }
}

/// Lazily initialize GStreamer on first video/media playback or decode rather
/// than at app startup, and rank `nvcodec` features to `Rank::NONE` (unless
/// `CHATTER_ALLOW_NVCODEC=1` is set) so `libgstnvcodec.so` never pulls
/// `libcuda.so`/`libnvrtc.so`/`/dev/nvidia-uvm` into the chat process.
#[cfg(feature = "desktop-gstreamer")]
pub fn ensure_gstreamer_initialized() -> bool {
    static INIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INIT.get_or_init(|| {
        #[cfg(target_os = "macos")]
        crate::platform::macos::prepare_bundled_gstreamer();
        match gstreamer::init() {
            Ok(()) => {
                disable_nvcodec_features();
                tracing::info!(
                    "GStreamer initialized lazily: {}",
                    gstreamer::version_string()
                );
                true
            }
            Err(e) => {
                tracing::warn!(
                    "GStreamer initialization failed: {} (media features may not work)",
                    e
                );
                false
            }
        }
    })
}

#[cfg(not(feature = "desktop-gstreamer"))]
pub fn ensure_gstreamer_initialized() -> bool {
    false
}

/// Global tokio runtime handle for use in Slint callbacks.
/// On Android, Slint's event loop doesn't preserve the tokio runtime context,
/// so tokio::spawn silently fails from callbacks. This handle is set once at
/// startup and used via `rt_handle().spawn(...)` instead of `tokio::spawn(...)`.
static RT_HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
#[cfg(target_os = "android")]
static ANDROID_CLIENT: std::sync::OnceLock<std::sync::Arc<chatter_core::client::ChatterClient>> =
    std::sync::OnceLock::new();
#[cfg(target_os = "android")]
static ANDROID_RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
#[cfg(target_os = "android")]
static ANDROID_CORE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(target_os = "android")]
static ANDROID_CONNECTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(target_os = "android")]
static ANDROID_SERVICES_READY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(target_os = "android")]
static ANDROID_HEADLESS_CONTEXT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
#[cfg(target_os = "android")]
thread_local! {
    /// The window on the Slint thread, for the app lock refresh above.
    static ANDROID_LOCK_WINDOW: std::cell::OnceCell<slint::Weak<MainWindow>> =
        const { std::cell::OnceCell::new() };
}
#[cfg(target_os = "android")]
static ANDROID_ACTIVITY_VISIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Kotlin reports actual window focus, including the first resume before
/// Slint's listener has a client. A prelaunched Activity is not foreground.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_MainActivity_nativeSetAppVisible(
    mut env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject,
    visible: jni::sys::jboolean,
) {
    env.with_env(|_| -> jni::errors::Result<()> {
        let visible: bool = visible;
        ANDROID_ACTIVITY_VISIBLE.store(visible, std::sync::atomic::Ordering::Release);
        if let Some(client) = ANDROID_CLIENT.get() {
            let _rt = android_runtime().enter();
            client.set_app_visible(visible);
            // Cover (or keep covering) the app the moment core says it is
            // locked — on pause too, so the recents thumbnail is the lock.
            let client = client.clone();
            let _ = slint::invoke_from_event_loop(move || {
                ANDROID_LOCK_WINDOW.with(|cell| {
                    if let Some(window) = cell.get().and_then(slint::Weak::upgrade) {
                        crate::bin_ui::features::app_lock::refresh(&window, &client);
                    }
                });
                if visible {
                    crate::bin_ui::features::static_images::wake();
                }
                crate::bin_ui::gif_state::set_app_visible(visible);
            });
        }
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>();
}

#[cfg(target_os = "android")]
fn android_runtime() -> &'static tokio::runtime::Runtime {
    ANDROID_RUNTIME.get_or_init(|| {
        // Match desktop's 4-worker cap instead of spawning 8 workers on
        // octa-core phones (cuts idle work-stealing and futex wakeups).
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("Android Tokio runtime")
    })
}

/// Non-blocking check so MessagingService skips acquiring a 60s startup
/// wakelock and spawning ChatterHeadlessStart when MainActivity already booted
/// the core services in this process.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_MessagingService_nativeIsCoreReady(
    _env: jni::EnvUnowned<'_>,
    _class: jni::objects::JClass,
) -> jni::sys::jboolean {
    ANDROID_SERVICES_READY.load(std::sync::atomic::Ordering::Acquire) as jni::sys::jboolean
}

/// Called on a Java-attached Service thread. The application global ref stays
/// alive for the process; native GameActivity glue may initialize the same
/// ndk-context later when the user opens the window.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_MessagingService_nativeStartHeadless(
    mut env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject,
    context: jni::objects::JObject,
) -> jni::sys::jboolean {
    let initialized = env
        .with_env(|env| -> jni::errors::Result<bool> {
            if ANDROID_HEADLESS_CONTEXT.get().is_some() {
                return Ok(true);
            }
            if !ndk_context::is_initialized() {
                let app = env
                    .call_method(
                        &context,
                        jni::jni_str!("getApplicationContext"),
                        jni::jni_sig!("()Landroid/content/Context;"),
                        &[],
                    )?
                    .l()?;
                let app = env.new_global_ref(app)?;
                let vm = env.get_java_vm()?;
                // SAFETY: both pointers belong to this process and the global
                // ref is intentionally retained for the process lifetime.
                unsafe {
                    ndk_context::initialize_android_context(
                        vm.get_raw().cast(),
                        app.into_raw().cast(),
                    );
                }
            }
            let path = env
                .call_method(
                    &context,
                    jni::jni_str!("getFilesDir"),
                    jni::jni_sig!("()Ljava/io/File;"),
                    &[],
                )?
                .l()?;
            let path = env
                .call_method(
                    &path,
                    jni::jni_str!("getAbsolutePath"),
                    jni::jni_sig!("()Ljava/lang/String;"),
                    &[],
                )?
                .l()?;
            let path = env.cast_local::<jni::objects::JString>(path)?;
            let path = path.try_to_string(&env)?;
            let _ = ANDROID_DATA_DIR.set(path);
            let _ = ANDROID_HEADLESS_CONTEXT.set(());
            Ok(true)
        })
        .resolve::<jni::errors::LogErrorAndDefault>();
    if !initialized {
        return false;
    }
    init_tracing();
    tracing::warn!(target: "chatter_ui::startup::headless_entered", "headless core entry");
    crate::platform::android::keystore::init();
    let runtime = android_runtime();
    let _ = RT_HANDLE.set(runtime.handle().clone());
    let result = runtime.block_on(async { android_core(false).await });
    match result {
        Ok(_) => {
            tracing::warn!(target: "chatter_ui::startup::headless_ready", "headless core ready");
            true
        }
        Err(error) => {
            tracing::warn!(target: "chatter_ui::startup::headless_failed", "Headless messaging startup failed: {error}");
            false
        }
    }
}

#[cfg(target_os = "android")]
async fn android_core(
    allow_signed_out: bool,
) -> Result<
    (std::sync::Arc<chatter_core::client::ChatterClient>, bool),
    chatter_core::client::StartupError,
> {
    tracing::info!("Android core: waiting for startup lock");
    let _lock = ANDROID_CORE_LOCK.lock().await;
    tracing::info!("Android core: startup lock acquired");
    if let Some(client) = ANDROID_CLIENT.get() {
        if !allow_signed_out && !client.is_logged_in() {
            return Err(chatter_core::client::StartupError {
                kind: chatter_core::client::StartupErrorKind::Other,
            });
        }
        if client.is_logged_in()
            && !ANDROID_SERVICES_READY.load(std::sync::atomic::Ordering::Acquire)
        {
            match client.start().await {
                Ok(()) => ANDROID_SERVICES_READY.store(true, std::sync::atomic::Ordering::Release),
                // The Activity/login already started services in this process —
                // exactly the state the background service wants. Services are
                // started by login WITHOUT going back through android_core, so
                // ANDROID_SERVICES_READY was never set and the service's reuse
                // call reaches here. Treat "already started" as success instead
                // of a fatal error: returning Err makes nativeStartHeadless
                // return false, so MessagingService.onStartCommand stopSelf()s
                // and kills the one ntfy SSE wake listener a backgrounded or
                // locked device has (no incoming-call ring, no background msgs).
                Err(chatter_core::client::ClientError::AlreadyStarted) => {
                    ANDROID_SERVICES_READY.store(true, std::sync::atomic::Ordering::Release)
                }
                Err(error) if !allow_signed_out => return Err(error.into()),
                Err(error) => tracing::warn!("Could not start services: {error}"),
            }
        }
        return Ok((
            client.clone(),
            ANDROID_CONNECTED.load(std::sync::atomic::Ordering::Acquire),
        ));
    }
    let data_dir = ANDROID_DATA_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| "/data/data/com.chatter.client/files".to_owned());
    let sink = std::sync::Arc::new(crate::platform::android::AndroidNotifications::new());
    if let Err(error) = sink.init_channel() {
        tracing::warn!("Notification channel: {error}");
    }
    let client = chatter_core::client::ChatterClient::builder()
        .data_dir(data_dir)
        .notification_sink(sink)
        .build()
        .map_err(chatter_core::client::StartupError::from)?;
    // The ChatState default is visible for desktop. A Service-first client
    // starts off screen, before any Activity callback can reach it.
    client.set_app_visible(ANDROID_ACTIVITY_VISIBLE.load(std::sync::atomic::Ordering::Acquire));
    tracing::info!("Android core: client opened");
    client.restore_session();
    if !client.is_logged_in() && !allow_signed_out {
        return Err(chatter_core::client::StartupError {
            kind: chatter_core::client::StartupErrorKind::Other,
        });
    }
    crate::platform::android::call_actions::register_call_client(client.clone());
    crate::platform::android::notification_route::register_client(client.clone());
    client.start_notification_listener();
    let connected = client
        .startup_connect(std::time::Duration::from_secs(5))
        .await;
    tracing::info!(connected, "Android core: startup connect completed");
    if client.is_logged_in() {
        match client.start().await {
            Ok(()) => ANDROID_SERVICES_READY.store(true, std::sync::atomic::Ordering::Release),
            Err(error) => tracing::warn!("Could not start services: {error}"),
        }
        client.start_authed_notification_streams();
    }
    #[cfg(feature = "mesh")]
    if client.mesh_enabled() {
        if let Err(error) = client.start_mesh().await {
            tracing::warn!("mesh: failed to start: {error}");
        }
    }
    ANDROID_CONNECTED.store(connected, std::sync::atomic::Ordering::Release);
    let _ = ANDROID_CLIENT.set(client.clone());
    // Window focus may have changed while the client was opening.
    client.set_app_visible(ANDROID_ACTIVITY_VISIBLE.load(std::sync::atomic::Ordering::Acquire));
    tracing::info!("Android core: client published");
    if !allow_signed_out && !ANDROID_SERVICES_READY.load(std::sync::atomic::Ordering::Acquire) {
        return Err(chatter_core::client::StartupError {
            kind: chatter_core::client::StartupErrorKind::Other,
        });
    }
    Ok((client, connected))
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_MainActivity_nativeNetworkChanged(
    _env: jni::EnvUnowned<'_>,
    _this: jni::objects::JObject,
    available: jni::sys::jboolean,
) {
    if let Some(client) = ANDROID_CLIENT.get() {
        client.default_network_changed(available);
    }
}

static STARTUP_STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static FIRST_FRAME_RECORDED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct ChatOpenFrame {
    started: std::time::Instant,
    kind: &'static str,
    slide_pending: bool,
    content_pending: bool,
    rows: usize,
    images: usize,
    seek_logged: bool,
}

static CHAT_OPEN_FRAME: std::sync::Mutex<Option<ChatOpenFrame>> = std::sync::Mutex::new(None);

pub(crate) fn trace_chat_open_started(started: std::time::Instant, kind: &'static str) {
    if let Ok(mut frame) = CHAT_OPEN_FRAME.lock() {
        *frame = Some(ChatOpenFrame {
            started,
            kind,
            slide_pending: true,
            content_pending: false,
            rows: 0,
            images: 0,
            seek_logged: false,
        });
    }
}

pub(crate) fn trace_chat_open_model(rows: usize, images: usize) {
    if let Ok(mut frame) = CHAT_OPEN_FRAME.lock() {
        if let Some(frame) = frame.as_mut() {
            frame.rows = rows;
            frame.images = images;
            frame.content_pending = true;
        }
    }
}

fn trace_chat_list_geometry(visible_height: f32, content_height: f32, seeking: bool) {
    if let Ok(mut open) = CHAT_OPEN_FRAME.lock() {
        if let Some(frame) = open.as_mut() {
            if seeking && !frame.seek_logged {
                tracing::info!(
                    kind = frame.kind,
                    stage = "tail_seek",
                    visible_height,
                    content_height,
                    elapsed_ms = frame.started.elapsed().as_millis(),
                    "conversation_open"
                );
                frame.seek_logged = true;
            }
        }
    }
}

/// Called by existing rendering notifiers so timing never replaces video/JNI hooks.
pub(crate) fn record_startup_frame(state: &slint::RenderingState) {
    if matches!(state, slint::RenderingState::AfterRendering) {
        if let Ok(mut open) = CHAT_OPEN_FRAME.lock() {
            if let Some(frame) = open.as_mut() {
                if frame.slide_pending {
                    tracing::info!(
                        kind = frame.kind,
                        stage = "first_slide_frame",
                        elapsed_ms = frame.started.elapsed().as_millis(),
                        "conversation_open"
                    );
                    frame.slide_pending = false;
                }
                if frame.content_pending {
                    tracing::info!(
                        kind = frame.kind,
                        stage = "first_content_frame",
                        rows = frame.rows,
                        images = frame.images,
                        elapsed_ms = frame.started.elapsed().as_millis(),
                        "conversation_open"
                    );
                    frame.content_pending = false;
                }
            }
        }
    }
    if matches!(state, slint::RenderingState::AfterRendering)
        && !FIRST_FRAME_RECORDED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        if let Some(started) = STARTUP_STARTED.get() {
            tracing::debug!(
                elapsed_ms = started.elapsed().as_millis(),
                "startup: first frame rendered"
            );
        }
    }
}

/// Get the tokio runtime handle. Panics if called before app_main.
pub fn rt_handle() -> &'static tokio::runtime::Handle {
    RT_HANDLE.get().expect("tokio runtime not initialized")
}

/// The headless Android core client, if startup has created it. Used by JNI
/// bridges that run outside the Activity (e.g. the UnifiedPush receiver).
#[cfg(target_os = "android")]
pub(crate) fn android_client() -> Option<std::sync::Arc<chatter_core::client::ChatterClient>> {
    ANDROID_CLIENT.get().cloned()
}

/// Set the runtime handle explicitly. First call wins; later calls are no-ops.
/// Used by the ui_wiring test harness, which has no `app_init` phase.
pub fn init_rt_handle(handle: tokio::runtime::Handle) {
    let _ = RT_HANDLE.set(handle);
}

/// Android: the app's internal data directory (`Context.getFilesDir()`),
/// resolved from `AndroidApp` or the Service's Context at startup.
/// Used by `app_init` to tell `ChatterClient` where to open the DB.
#[cfg(target_os = "android")]
static ANDROID_DATA_DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Android entry point — called by android-activity glue.
///
/// Runs on the dedicated android_main pthread that android-activity spawns.
/// That thread owns the Looper; `AndroidApp::poll_events` (and therefore the
/// Slint event loop) must run on this same thread. We cannot rehost the
/// event loop elsewhere, so all initialization and the event loop execute
/// inline here.
///
/// Modals and overlays in `ui/app.slint` are wrapped in `if cond:` blocks so
/// their generated inner components become `sp::Conditional<...>` instead of
/// being embedded inline in `InnerApp_root`. Without that wrapping the
/// stack frame for `MainWindow::new()` exceeds the ~2MB default bionic
/// thread stack and we crash with SIGSEGV inside Slint codegen.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: i_slint_backend_android_activity::AndroidApp) {
    let data_dir = app
        .internal_data_path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/data/data/com.chatter.client/files".to_string());
    let _ = ANDROID_DATA_DIR.set(data_dir);
    init_tracing();
    tracing::info!("Android Activity entry");

    // Kotlin window focus owns visibility. Slint Pause still flushes drafts.
    let visibility_window: std::rc::Rc<std::cell::OnceCell<slint::Weak<MainWindow>>> =
        Default::default();
    let listener_window = visibility_window.clone();
    slint::platform::set_platform(Box::new(
        i_slint_backend_android_activity::AndroidPlatform::new_with_event_listener(
            app,
            move |event| {
                use i_slint_backend_android_activity::android_activity::{MainEvent, PollEvent};
                let visible = match event {
                    PollEvent::Main(MainEvent::Resume { .. }) => true,
                    PollEvent::Main(MainEvent::Pause) => false,
                    _ => return,
                };
                if !visible {
                    // Screen locked or app backgrounded: pause GIF timers and
                    // drop decoded images so no 30/60 Hz timer runs off-screen.
                    crate::bin_ui::gif_state::set_app_visible(false);
                    crate::bin_ui::decode_cache::on_lock();
                    if let Some(window) = listener_window.get().and_then(slint::Weak::upgrade) {
                        window.invoke_cancel_composer_keyboard_handover();
                        // The process may be killed while paused: store the
                        // draft now rather than after the autosave delay.
                        if let Some(client) = ANDROID_CLIENT.get() {
                            crate::bin_ui::features::composer::flush_drafts(&window, client);
                        }
                    } else if let Some(client) = ANDROID_CLIENT.get() {
                        // Recovery still needs a lifecycle checkpoint without a UI handle.
                        client.flush_composer_persistence();
                    }
                }
                if visible {
                    if let Some(window) = listener_window.get().and_then(slint::Weak::upgrade) {
                        window.invoke_refresh_screen_protection();
                    }
                }
                if let (Some(window), Some(client)) = (
                    listener_window.get().and_then(slint::Weak::upgrade),
                    ANDROID_CLIENT.get(),
                ) {
                    crate::bin_ui::features::app_lock::refresh(&window, client);
                }
            },
        )
        .with_refresh_rate_vote(crate::platform::android::activity::set_ui_moving)
        .with_text_input_bridge(crate::platform::android::text_input::Bridge),
    ))
    .expect("Failed to set Android platform");

    // The SQLCipher passphrase and mesh seal key are Keystore-sealed; the
    // wrapper must be in place before `app_init` builds the client.
    crate::platform::android::keystore::init();
    if let Some(label) = crate::platform::android::activity::device_label() {
        chatter_core::client::ChatterClient::set_platform_device_label(label);
    }
    crate::platform::android::video_thumbnail::init();

    // Two-phase startup (see desktop `app_main` for the same split):
    //   Phase 1: block_on(app_init) while the reactor is polling.
    //   Phase 2: leave block_on, enter runtime ctx, run Slint event loop.
    // Running `window.run()` inside `block_on` would stall the I/O reactor
    // and kill any in-flight gRPC streams bound to it.
    let rt = android_runtime();
    let _guard = rt.enter();
    let app_state = loop {
        match rt.block_on(app_init()) {
            Ok(state) => break state,
            Err(error) if show_startup_error(error) => continue,
            Err(_) => return,
        }
    };
    let _ = visibility_window.set(slint::ComponentHandle::as_weak(&app_state.window));
    ANDROID_LOCK_WINDOW.with(|cell| {
        let _ = cell.set(slint::ComponentHandle::as_weak(&app_state.window));
    });

    // Safe-area insets (status bar, nav bar, IME) are now bound in `app.slint`
    // directly off the Window's built-in `safe-area-insets` and
    // `virtual-keyboard-size` out properties — Slint's Android backend feeds
    // them via `WindowInsetsCompat`, so no manual JNI polling is needed.

    // Request runtime permissions now the activity is resumed. Notifications
    // belong at startup; mic/camera ideally move to on-demand (before a call),
    // but requesting here surfaces the grant dialogs so the features work at
    // all. Fire-and-forget — outcomes are logged via the JNI result callback.
    // Only notifications at startup; mic/camera are requested on-demand when a
    // call starts (see features/calls/outgoing.rs) so we don't prompt for
    // hardware the user may never use.
    use crate::platform::android::permissions;
    permissions::request(&[permissions::POST_NOTIFICATIONS]);
    crate::platform::android::system_settings::prepare_full_screen_call_prompt();

    // Register CameraX as chatter-core's video capture backend so calls can
    // publish camera video (chatter-core drives capture, this feeds it frames).
    crate::platform::android::camera::init();
    crate::platform::android::screen::init();

    crate::platform::android::activity::clear_launch_cover_after_first_frame(
        slint::ComponentHandle::window(&app_state.window),
    );

    app_run(app_state);
}

/// State produced by async init, consumed by the sync event loop.
pub struct AppState {
    window: MainWindow,
    ui_ctx: std::sync::Arc<chatter_core::client::ChatterClient>,
    shutdown_token: CancellationToken,
    #[cfg(target_os = "linux")]
    tray_handle: Option<chatter_core::system::TrayHandle>,
}

/// Anon Mode: enforce default-off on every fresh window and mirror the `onion`
/// Cargo feature into `AnonMode.onion-built`.
///
/// The core flag is already false (in-memory AtomicBool); this keeps the Slint
/// global in sync defensively. Auto-revert on restart is the privacy property
/// of this feature; do NOT persist this flag.
///
/// STUB-1: mirror `onion` exactly as the `jarvis` block in `app_init` mirrors
/// its own. Shield itself is offered in every build (it is the anonymous-mailbox
/// mode); only the sidebar's Tor status dot is gated on `onion-built`, because
/// without Tor it would be a permanent red.
///
/// Public so the headless UI suite drives the real mirror rather than reading
/// the Slint default back (which equals `cfg!(feature = "onion")` only in a
/// build without `onion`).
pub fn mirror_anon_mode_build(window: &MainWindow) {
    use slint::ComponentHandle;
    window.global::<AnonMode>().set_enabled(false);
    window
        .global::<AnonMode>()
        .set_onion_built(cfg!(feature = "onion"));
}

static TRACING_INITIALIZED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

fn init_tracing() {
    TRACING_INITIALIZED.get_or_init(|| {
        use tracing_subscriber::{Layer, prelude::*};
        let normal_filter = if cfg!(debug_assertions) {
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into())
        } else {
            // Release logs must not be made verbose through RUST_LOG.
            tracing_subscriber::EnvFilter::new("warn")
        }
        // Call setup uses only constant metadata targets; event values still
        // go through the unchanged release redactor.
        .add_directive("call_setup=info".parse().unwrap())
        .add_directive("gif_playback=info".parse().unwrap())
        .add_directive("network_transport=info".parse().unwrap())
        .add_directive("glycin=warn".parse().unwrap())
        .add_directive("glycin_utils=warn".parse().unwrap())
        .add_directive("zbus=warn".parse().unwrap());
        let stage_trace = tor_stage_trace::TorStageTrace::open().map(|trace| {
            trace.with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                *meta.level() <= tracing::Level::DEBUG
                    && (meta.target() == chatter_core::client::ONION_TRANSPORT_LOG_TARGET
                        || meta.target().starts_with("tor_dirmgr")
                        || (tor_stage_trace::dial_active()
                            && (meta.target().starts_with("tor_hsclient")
                                || meta.target().starts_with("tor_circmgr"))))
            }))
        });
        // Debug builds keep full event values for development; release builds
        // never format event values (identifiers, errors, message text).
        let (full_layer, redacted_layer) = if cfg!(debug_assertions) {
            (
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_writer(app_log::writer)
                        .with_filter(normal_filter),
                ),
                None,
            )
        } else {
            (
                None,
                Some(
                    tracing_subscriber::fmt::layer()
                        .with_writer(app_log::writer)
                        .event_format(redacted_log::RedactedEventFormatter)
                        .with_filter(normal_filter),
                ),
            )
        };
        let _ = tracing_subscriber::registry()
            .with(full_layer)
            .with(redacted_layer)
            .with(stage_trace)
            .try_init();
    });
}

/// Phase 1: Async initialization (runs inside block_on — reactor is active).
/// Creates client, gRPC channels, window, and wires callbacks.
/// Returns state for the sync event loop phase, or a typed error to show when
/// client initialization fails before the normal window can be created.
pub async fn app_init() -> Result<AppState, chatter_core::client::StartupError> {
    let startup_started = std::time::Instant::now();
    let _ = STARTUP_STARTED.set(startup_started);
    let _ = RT_HANDLE.set(tokio::runtime::Handle::current());

    // NB: LiveKit/webrtc's android init (initialize_android) runs from
    // MainActivity.onCreate via nativeInitWebrtc — it must execute on the Java
    // main thread so libwebrtc can resolve its bundled Java classes through the
    // app classloader. See platform::android::activity.

    let shutdown_token = CancellationToken::new();

    init_tracing();

    tracing::info!("Chatter Client v0.1.0 ({})", std::env::consts::OS);

    // SIGINT handler — register BEFORE GStreamer / Slint / LiveKit init.
    // Several of those libs touch signal masks or install their own
    // handlers on native threads, and if `tokio::signal::ctrl_c` is
    // registered after them its installation can lose the race (or its
    // signal handler thread can end up with SIGINT masked). Registering
    // first means tokio's `sigaction` is in place before anyone else
    // can interfere. The handler only posts the quit event; the real
    // cleanup (leave call, stop services) runs in `app_run` after
    // `window.run()` returns, via `ChatterClient::shutdown`.
    #[cfg(not(target_os = "android"))]
    {
        let shutdown_token = shutdown_token.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("Ctrl+C received, initiating shutdown...");
                shutdown_token.cancel();
                slint::quit_event_loop().ok();
            }
        });
    }

    if !init_antidebug() {
        tracing::warn!(
            "Security: Continuing with debugger detected - sensitive data may be exposed"
        );
    }

    // Only Linux's hardware video path (gl_linux.rs) needs a GLES/EGL context.
    // Windows uses D3D11 and macOS has no hw video path at all (see
    // video/mod.rs), so forcing GLES there just risks the platform's default,
    // better-tested Slint renderer (e.g. ANGLE's GLES-on-macOS emulation is
    // known to mishandle window resize/backing-layer sizing).
    #[cfg(target_os = "linux")]
    if let Err(e) = slint::BackendSelector::new()
        .backend_name("winit".into())
        .require_opengl_es()
        .select()
    {
        tracing::warn!(
            "OpenGL ES backend not available: {} (falling back to default)",
            e
        );
    } else {
        tracing::info!("Slint OpenGL ES backend selected for hardware-accelerated video");
    }

    #[cfg(target_os = "android")]
    let (client, connected) = android_core(true).await?;

    #[cfg(not(target_os = "android"))]
    #[allow(unused_mut)]
    let mut builder = chatter_core::client::ChatterClient::builder();
    #[cfg(not(target_os = "android"))]
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) => {
            let error = chatter_core::client::StartupError::from(e);
            tracing::error!(kind = ?error.kind, "Failed to initialize application");
            return Err(error);
        }
    };
    // Overlap Tor directory/guard work with UI/login. This never contacts the
    // Chatter service, including when signed out on the Shield sign-in screen.
    #[cfg(not(target_os = "android"))]
    client.prewarm_tor();
    let ui_ctx = client.clone();

    // Let incoming-call notification actions (Accept/Decline) reach the client.
    // Restore a saved device-auth session before the first RPC runs.
    #[cfg(not(target_os = "android"))]
    ui_ctx.restore_session();

    // Server contact at startup — chatter-core decides: signed in, it connects
    // (bounded, because nothing is drawn until `app_init` returns) and starts
    // the reachability monitor; signed out, it contacts nothing until a
    // sign-in action, so choosing Shield on the sign-in screen leaks nothing.
    #[cfg(not(target_os = "android"))]
    const BOOT_CONNECT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
    #[cfg(not(target_os = "android"))]
    let connected = client.startup_connect(BOOT_CONNECT_BUDGET).await;

    let window = MainWindow::new().expect("Failed to create window");
    window
        .global::<crate::ChatPane>()
        .on_list_geometry(trace_chat_list_geometry);
    // Native winit window is created later, on show. The id has to be set
    // before that, and the Slint platform exists only after `MainWindow::new`.
    #[cfg(target_os = "linux")]
    crate::platform::linux::apply_desktop_app_id();

    // The register form's Server URL field is required to submit, and until now
    // it was only ever filled in dev mode. On a phone there is no shell to set
    // CHATTER_SERVER_URL in, so an empty field meant a dead Create Account
    // button. Seed it with the endpoint the client is already connected to.
    window
        .global::<crate::AuthFlow>()
        .set_register_server_url(ui_ctx.endpoint().into());
    // Same for Sign In, which had no binding at all: the field started empty and
    // the only way to fill it was the LAN preset, which was a hardcoded
    // 192.168.0.7 that resolved to nothing on any other network.
    window
        .global::<crate::AuthFlow>()
        .set_login_server_url(ui_ctx.endpoint().into());
    window
        .global::<crate::AuthFlow>()
        .set_configured_server_url(ui_ctx.endpoint().into());
    window
        .global::<crate::AuthFlow>()
        .set_show_dev_server_controls(cfg!(feature = "dev-auto-register"));

    // Touch platform: touch-sized targets and gestures. The phone layout
    // (single pane, bottom nav) is NOT implied — app.slint's `compact-layout`
    // picks it from the window's logical width, so a tablet gets two panes.
    #[cfg(target_os = "macos")]
    window.global::<crate::DesktopChrome>().set_macos(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    window.global::<crate::DesktopChrome>().set_frame_inset(8.0);
    #[cfg(any(target_os = "android", target_os = "ios"))]
    window.set_is_mobile_platform(true);
    #[cfg(target_os = "ios")]
    {
        use i_slint_backend_winit::WinitWindowAccessor;
        window
            .global::<crate::InputPolicy>()
            .set_dismiss_after_send(true);
        window
            .global::<crate::InputPolicy>()
            .set_keyboard_includes_safe_area(true);
        let weak = window.as_weak();
        window
            .global::<crate::InputPolicy>()
            .on_dismiss_native_keyboard(move || {
                if let Some(w) = weak.upgrade() {
                    // A destroyed Slint TextInput cannot deliver FocusOut. Resign
                    // UIKit's responder explicitly when its route has gone away.
                    w.window()
                        .with_winit_window(|native| native.set_ime_allowed(false));
                }
            });
    }

    // Let the notification "Accept" activity-intent drive the in-app accept flow.
    #[cfg(target_os = "android")]
    {
        crate::platform::android::call_actions::register_main_window(window.as_weak());
        crate::platform::android::system_settings::apply_full_screen_call_state(&window);
    }
    #[cfg(target_os = "android")]
    crate::platform::android::notification_route::register_window(window.as_weak());

    // Recompute from core whenever the visible route changes. The Slint
    // callback carries no security decision or conversation identifier.
    #[cfg(target_os = "android")]
    {
        let weak = window.as_weak();
        let protection_client = client.clone();
        window.on_refresh_screen_protection(move || {
            if let Some(w) = weak.upgrade() {
                // A tablet keeps the chat on screen beside or under the
                // Calls / Contacts panels; only a phone's tab replaces it.
                let chat_visible = w.get_current_view() == "main"
                    && (!w.get_compact_layout()
                        || w.global::<crate::SidebarPane>().get_active_tab() == "chats")
                    && w.get_chat_content_visible();
                let recovery_visible = w.get_active_modal() == "recovery-codes";
                let exiting_kind = (w.get_compact_layout()
                    && !w.global::<crate::SidebarPane>().get_mobile_show_chat()
                    && w.get_chat_content_visible())
                .then(|| {
                    crate::bin_ui::converters::conversation_type(
                        w.global::<crate::ChatPane>().get_conversation_kind(),
                    )
                });
                crate::platform::android::activity::set_secure(
                    protection_client.requires_screen_protection(
                        chat_visible,
                        recovery_visible,
                        exiting_kind,
                    ),
                );
            }
        });
        window.invoke_refresh_screen_protection();
    }

    // Earpiece / speaker / headset routing for calls; the speaker button
    // becomes a toggle bound to the real route.
    #[cfg(all(target_os = "android", feature = "call-ui"))]
    crate::platform::android::audio_route::install(&window);

    // Jarvis feature gate: flip the Slint global so jarvis surfaces render.
    // Slint can't `cfg`-gate, so we use a runtime bool driven by the Cargo feature.
    #[cfg(feature = "jarvis")]
    {
        use slint::ComponentHandle;
        window.global::<JarvisGlobal>().set_enabled(true);
        window
            .global::<JarvisGlobal>()
            .set_opted_in(ui_ctx.remote_ai_enabled());
    }

    // FEAT-5: the create-channel "AI assistant" template. Same mirror pattern,
    // but off by default — the path cannot supply the provider API key the
    // server requires, so the template always produced an empty channel. The
    // Slint block is compiled and renders as nothing until the
    // `ai-channel-template` Cargo feature is built. See ui/ai/ai_global.slint.
    {
        use slint::ComponentHandle;
        window
            .global::<AiIntegrationGlobal>()
            .set_channel_template_enabled(cfg!(feature = "ai-channel-template"));
    }

    {
        use slint::ComponentHandle;
        window
            .global::<AvatarText>()
            .on_initials(|name| chatter_core::ui::message_row::initials_from_name(&name).into());
        window
            .global::<EmojiText>()
            .on_jumbo_count(|text| chatter_core::util::emoji::jumbo_count(&text) as i32);
    }

    mirror_anon_mode_build(&window);

    // Touch feedback. One binding site for the whole app — see the module docs.
    bin_ui::haptics::install(&window);

    // Record the window for lazy video/call GL texture upload without
    // installing a rendering notifier or initializing GStreamer at boot,
    // keeping Skia partial rendering enabled while idle.
    bin_ui::video::register_window(&window);

    // The mesh comes up regardless of login. It is serverless by design — no
    // RPC, no account, no internet required — and the situations it exists for
    // are precisely the ones where nobody is signing in to anything. Starting it
    // inside the authenticated branch below would have made it useless exactly
    // when it matters. A failure is logged and the app continues.
    #[cfg(feature = "mesh")]
    {
        // The user's own switch, checked here and nowhere else. Off means the
        // radio never comes up at all this session — not that it starts and is
        // then stopped, which would advertise this device to everyone in range
        // for as long as startup takes.
        #[cfg(not(target_os = "android"))]
        {
            if client.mesh_enabled() {
                match client.start_mesh().await {
                    Ok(()) => tracing::info!("mesh: started"),
                    Err(error) => {
                        tracing::warn!("mesh: failed to start, continuing without it: {error}")
                    }
                }
            } else {
                tracing::info!("mesh: off by preference; the radio was not started");
            }
        }
        window
            .global::<MeshGlobal>()
            .set_mesh_on(client.mesh_enabled());
    }

    // Tor status indicator: event-driven mirror of process-global Tor status
    // into the Slint `TorStatus` global (zero idle polling).
    {
        let weak_for_tor = window.as_weak();
        let mut rx = client.subscribe_tor_status();
        tokio::spawn(async move {
            let mut last = -1i32;
            loop {
                let s = *rx.borrow_and_update();
                if s != last {
                    last = s;
                    let weak = weak_for_tor.clone();
                    if slint::invoke_from_event_loop(move || {
                        use slint::ComponentHandle;
                        if let Some(w) = weak.upgrade() {
                            w.global::<TorStatus>().set_state(s);
                        }
                    })
                    .is_err()
                    {
                        break;
                    }
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
    }

    window
        .global::<crate::AuthFlow>()
        .set_is_signed_in(ui_ctx.is_logged_in());

    if ui_ctx.is_logged_in() {
        if ui_ctx.current_user().is_some() {
            ui_ctx.publish_restored_auth_state();
            tracing::info!("Restored auth state");
        }

        bin_ui::features::auth::initial_data::show_cached_chat_rows(&window, &ui_ctx);
        window.set_current_view("main".into());

        if !connected {
            tracing::info!(
                "Starting in offline mode — gRPC calls will retry when server becomes available"
            );
        }
        let domain_rx = ui_ctx.subscribe_events();
        #[cfg(not(target_os = "android"))]
        if let Err(e) = client.start().await {
            tracing::warn!(
                "Could not start services: {} (some features may not work)",
                e
            );
        }

        let weak_window = window.as_weak();
        bin_ui::features::auth::session_tasks::restart_session_event_subscribers(
            weak_window.clone(),
            &ui_ctx,
            Some(domain_rx),
        );

        {
            let ui_ctx_for_events = ui_ctx.clone();
            tokio::spawn(async move {
                bin_ui::features::auth::load_initial_data(weak_window, &ui_ctx_for_events).await;
                // As after a sign-in (login.rs): a restored session published
                // no presence, applied no saved manual status and ran no
                // auto-away timer, so a restarted client read "last seen"
                // to its contacts while in use.
                ui_ctx_for_events.initialize_presence().await;
            });
        }
    } else {
        let has_registered_before = ui_ctx.has_registered_before();
        if has_registered_before {
            window.set_current_view("login".into());
            // Still unlinked from a previous run: say so, as Signal keeps its
            // "Unlinked" banner up until the device is linked again.
            if let Some(notice) = ui_ctx.device_unlinked_notice() {
                window
                    .global::<crate::AuthFlow>()
                    .set_login_error(notice.into());
            }
        } else {
            window.set_current_view("register".into());
        }
    }

    bin_ui::features::wire_all(&window, &ui_ctx);

    // System tray (Linux only — StatusNotifierItem via ksni)
    #[cfg(target_os = "linux")]
    let tray_handle = {
        match chatter_core::system::SystemTray::spawn() {
            Ok((tray_controller, handle, mut event_rx)) => {
                tracing::info!("System tray initialized");

                // Intercept WM close (e.g. Super+Q / close button) and hide to
                // the system tray instead of exiting, matching Telegram's flow.
                // Only installed when a real SNI tray host exists so headless
                // or tray-less sessions still exit cleanly on close.
                let weak_for_close = window.as_weak();
                let ui_ctx_for_close = ui_ctx.clone();
                window.window().on_close_requested(move || {
                    tracing::info!("Window close requested; hiding to system tray");
                    if let Some(w) = weak_for_close.upgrade() {
                        prepare_window_hide_to_tray(&w, &ui_ctx_for_close);
                    }
                    slint::CloseRequestResponse::HideWindow
                });

                // Forward tray menu/click events → Slint window
                let weak_for_tray = window.as_weak();
                let ui_ctx_for_tray = ui_ctx.clone();
                let shutdown_for_tray = shutdown_token.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = shutdown_for_tray.cancelled() => break,
                            event = event_rx.recv() => {
                                match event {
                                    Some(chatter_core::system::TrayMessage::OpenWindow) => {
                                        let weak = weak_for_tray.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            if let Some(w) = weak.upgrade() {
                                                if !w.window().is_visible() {
                                                    show_window_from_tray(&w);
                                                }
                                            }
                                        });
                                    }
                                    Some(chatter_core::system::TrayMessage::ToggleWindow) => {
                                        let weak = weak_for_tray.clone();
                                        let ui_ctx = ui_ctx_for_tray.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            if let Some(w) = weak.upgrade() {
                                                if w.window().is_visible() {
                                                    prepare_window_hide_to_tray(&w, &ui_ctx);
                                                    if let Err(err) = w.window().hide() {
                                                        tracing::warn!(
                                                            "Failed to hide window to system tray: {err}"
                                                        );
                                                    }
                                                } else {
                                                    show_window_from_tray(&w);
                                                }
                                            }
                                        });
                                    }
                                    Some(chatter_core::system::TrayMessage::Quit) | None => {
                                        slint::quit_event_loop().ok();
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });

                // Forward unread count changes to tray badge without waking
                // the Slint UI thread when the count has not changed.
                let tray_for_unread = tray_controller.clone();
                let client_for_unread = ui_ctx.clone();
                let shutdown_for_unread = shutdown_token.clone();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                    let mut last_count = 0u32;
                    loop {
                        tokio::select! {
                            _ = shutdown_for_unread.cancelled() => break,
                            _ = interval.tick() => {
                                let count = client_for_unread.desktop_tray_unread_count();
                                if count != last_count {
                                    last_count = count;
                                    let tray = tray_for_unread.clone();
                                    let _ = tokio::task::spawn_blocking(move || {
                                        tray.set_unread_count(count);
                                    })
                                    .await;
                                }
                            }
                        }
                    }
                });

                Some(handle)
            }
            Err(e) => {
                tracing::warn!("Failed to initialize system tray: {}", e);
                None
            }
        }
    };

    // Dev-mode auto-register. The whole path — including its fixed, publicly
    // known password and PIN — is COMPILED OUT unless the `dev-auto-register`
    // cargo feature is on, so the credentials cannot exist in a shipped binary.
    //
    // It used to be gated on a RUNTIME `target_os` test, which is true for every
    // Android build including release ones, so a shipped APK auto-registered an
    // account with credentials anyone can read here. Same mistake the
    // dev sealed-sender trust root made with `cfg(debug_assertions)`, and the
    // same fix — an explicit cargo feature (Cargo.toml:47-57 of the workspace,
    // chatter-core/src/config.rs:326).
    #[cfg(feature = "dev-auto-register")]
    dev_auto_register(&window, &ui_ctx);

    // Anti-debug check (Linux desktop only; compiled no-op on Android).
    #[cfg(target_os = "linux")]
    {
        let shutdown_for_antidebug = shutdown_token.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = shutdown_for_antidebug.cancelled() => break,
                    _ = interval.tick() => { let _ = antidebug_check(); }
                }
            }
        });
    }

    tracing::debug!(
        elapsed_ms = startup_started.elapsed().as_millis(),
        "startup: UI initialized"
    );
    Ok(AppState {
        window,
        ui_ctx: client,
        shutdown_token,
        #[cfg(target_os = "linux")]
        tray_handle,
    })
}

fn show_startup_error(error: chatter_core::client::StartupError) -> bool {
    use slint::ComponentHandle;
    use std::cell::Cell;
    use std::rc::Rc;

    let window = StartupErrorWindow::new().expect("Failed to create startup error window");
    window.set_error_message(error.message().into());
    window.set_error_details(error.details().into());
    let retry = Rc::new(Cell::new(false));
    let retry_requested = retry.clone();
    let weak = window.as_weak();
    window.on_retry(move || {
        retry_requested.set(true);
        if let Some(window) = weak.upgrade() {
            let _ = window.hide();
        }
        let _ = slint::quit_event_loop();
    });
    #[cfg(target_os = "android")]
    crate::platform::android::activity::clear_launch_cover_after_first_frame(window.window());
    window.run().expect("Failed to run startup error window");
    retry.get()
}

/// Register a throwaway development account on first launch so a dev build lands
/// in the app instead of on the register screen.
///
/// Compiled out entirely unless the `dev-auto-register` cargo feature is enabled
/// — this function and every literal in it. That feature is enabled by
/// `dev-run.sh` (desktop) and by `android/build-android.sh` (the debug APK that
/// targets the local docker-compose stack); nothing else turns it on, and it is
/// deliberately not in `default`.
///
/// Desktop additionally requires `CHATTER_DEV=1` at runtime, so a dev-featured
/// desktop build does not auto-register on every launch. Android has no way to
/// set an env var before `android_main`, so there the feature flag alone is the
/// switch.
#[cfg(feature = "dev-auto-register")]
fn dev_auto_register(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    // Desktop opt-in, per run.
    #[cfg(not(target_os = "android"))]
    if std::env::var("CHATTER_DEV").is_err() {
        return;
    }

    if ui_ctx.is_logged_in() || ui_ctx.has_registered_before() {
        return;
    }

    let suffix: u16 = rand::random();
    let username = format!("dev{}", suffix);
    let display_name = format!("Dev User {}", suffix);
    let password = "devpass123";
    // PIN must satisfy `crypto::svr::validate_pin`: 8-64 ASCII printable AND
    // clear the entropy floor (audit M1). Mixed alnum -> ~46 bits, passes.
    // (was "123456", then "12345678" — both rejected now.)
    let pin = "devpin123";

    // Use the same endpoint as startup and the normal authentication screens.
    // Build-time Android overrides are resolved by core, including production.
    let server_url = ui_ctx.endpoint();

    window
        .global::<crate::AuthFlow>()
        .set_register_username(username.clone().into());
    window
        .global::<crate::AuthFlow>()
        .set_register_display_name(display_name.clone().into());
    window
        .global::<crate::AuthFlow>()
        .set_register_password(password.into());
    window
        .global::<crate::AuthFlow>()
        .set_register_confirm_password(password.into());
    window
        .global::<crate::AuthFlow>()
        .set_register_pin(pin.into());
    window
        .global::<crate::AuthFlow>()
        .set_register_server_url(server_url.clone().into());

    tracing::info!(
        "DEV MODE: Auto-registering as {} ({}) against {}",
        username,
        display_name,
        server_url
    );
    window.global::<crate::AuthFlow>().invoke_register(
        username.into(),
        password.into(),
        display_name.into(),
        pin.into(),
        server_url.into(),
    );
}

#[cfg(target_os = "linux")]
fn prepare_window_hide_to_tray(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let _rt = rt_handle().enter();
    bin_ui::features::composer::flush_drafts(window, ui_ctx);
    ui_ctx.set_app_visible(false);
    bin_ui::gif_state::set_app_visible(false);
    bin_ui::features::app_lock::on_focus_changed(window, ui_ctx, false);
}

#[cfg(target_os = "linux")]
fn show_window_from_tray(window: &MainWindow) {
    if let Err(err) = window.window().show() {
        tracing::warn!("Failed to restore window from system tray: {err}");
        return;
    }
    bin_ui::gif_state::set_app_visible(true);
    bin_ui::features::static_images::wake();
}

/// Phase 2: Sync event loop (runs OUTSIDE block_on — rt.enter() keeps reactor accessible).
/// Slint owns the thread. Tokio worker threads handle async I/O.
fn app_run(state: AppState) {
    #[cfg(target_vendor = "apple")]
    state
        .window
        .global::<Typography>()
        .set_font_family_emoji("Apple Color Emoji".into());
    // macOS: the native NSWindow only exists once the platform window has
    // actually been created, which needs at least one event-loop iteration
    // after the window is shown (see platform::macos's docs) — in practice a
    // single Duration::ZERO tick isn't always enough (observed: still no
    // NSWindow on the very first tick), so retry a bounded number of times
    // at a short interval instead of gambling on one fixed delay.
    #[cfg(target_os = "macos")]
    let _unified_titlebar_timer = {
        let weak = state.window.as_weak();
        let attempts_left = std::cell::Cell::new(20u32); // ~1s at 50ms, generous margin
        let timer = std::rc::Rc::new(slint::Timer::default());
        let timer_handle = timer.clone();
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(50), move || {
            let Some(w) = weak.upgrade() else { return };
            if crate::platform::macos::apply_unified_titlebar(w.window()) {
                w.set_macos_titlebar_height(crate::platform::macos::TITLEBAR_HEIGHT);
                w.set_macos_traffic_lights_width(crate::platform::macos::TRAFFIC_LIGHTS_WIDTH);
                // AppKit finishes its titlebar layout after the style change.
                let weak = w.as_weak();
                slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
                    if let Some(w) = weak.upgrade() {
                        crate::platform::macos::refresh_window_button_insets(w.window());
                    }
                });
                timer_handle.stop();
            } else {
                let left = attempts_left.get().saturating_sub(1);
                attempts_left.set(left);
                if left == 0 {
                    tracing::warn!("macOS titlebar: gave up after repeated attempts, window handle never became available");
                    timer_handle.stop();
                }
            }
        });
        timer
    };

    // Run Slint event loop. When a Linux system tray is active, closing the
    // window hides it to the tray instead of quitting, so keep the loop alive
    // until an explicit quit (tray Quit, Ctrl+C, or updater restart).
    #[cfg(target_os = "linux")]
    let keep_alive_in_tray = state.tray_handle.is_some();
    #[cfg(not(target_os = "linux"))]
    let keep_alive_in_tray = false;

    if keep_alive_in_tray {
        state
            .window
            .show()
            .expect("Failed to show application window");
        slint::run_event_loop_until_quit().expect("Failed to run application event loop");
    } else {
        state.window.run().expect("Failed to run application");
    }

    // Shutdown
    tracing::info!("Event loop exited, signaling shutdown...");
    // Whatever the composer still holds outlives this exit.
    bin_ui::features::composer::flush_drafts(&state.window, &state.ui_ctx);
    bin_ui::features::auth::session_tasks::abort_session_event_subscribers();
    state.shutdown_token.cancel();
    tracing::info!("Shutting down services...");

    // Spawn async shutdown on the runtime and wait via sync channel.
    // We can't use block_on here because desktop's #[tokio::main] already
    // has an active block_on on this thread — nesting would panic.
    #[cfg(target_os = "linux")]
    let tray_handle = state.tray_handle;
    let ui_ctx = state.ui_ctx;
    let (tx, rx) = std::sync::mpsc::channel();
    rt_handle().spawn(async move {
        #[cfg(target_os = "linux")]
        if let Some(tray_handle) = tray_handle {
            let _ = tokio::task::spawn_blocking(move || tray_handle.shutdown()).await;
        }
        if ui_ctx.has_auth_identity() {
            tracing::info!("Sending offline presence before shutdown...");
            ui_ctx.shutdown_presence().await;
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        ui_ctx.shutdown().await;
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_secs(5));

    tracing::info!("Shutdown complete, exiting...");

    // Android: `_exit`, never `exit`. `exit` runs atexit handlers and C++
    // static destructors while the framework's own threads are still live —
    // HWUI's hwuiTask workers then lock a destroyed mutex and abort (SIGABRT,
    // SI_QUEUE, thread hwuiTask1). Nothing of ours needs a destructor here:
    // shutdown above already flushed what matters.
    #[cfg(target_os = "android")]
    {
        unsafe extern "C" {
            fn _exit(status: std::ffi::c_int) -> !;
        }
        unsafe { _exit(0) }
    }
    #[cfg(not(target_os = "android"))]
    std::process::exit(0);
}

/// Desktop entry point. Runs init then event loop inside tokio runtime's block_on.
/// On desktop, tokio worker threads keep the reactor alive while window.run() blocks.
pub async fn app_main() {
    loop {
        match app_init().await {
            Ok(state) => {
                app_run(state);
                break;
            }
            Err(error) if show_startup_error(error) => continue,
            Err(_) => break,
        }
    }
}

#[cfg(all(test, feature = "desktop-gstreamer"))]
mod gstreamer_nvcodec_tests {
    use super::*;
    use gstreamer::prelude::*;

    #[test]
    fn nvcodec_feature_matcher_catches_nvidia_decoders_without_false_positives() {
        assert!(is_nvcodec_feature_name("nvcodec"));
        assert!(is_nvcodec_feature_name("nvh264dec"));
        assert!(is_nvcodec_feature_name("nvav1dec"));
        assert!(is_nvcodec_feature_name("nvh265enc"));
        assert!(is_nvcodec_feature_name("nvcudascale"));
        assert!(!is_nvcodec_feature_name("avdec_h264"));
        assert!(!is_nvcodec_feature_name("decodebin3"));
        assert!(!is_nvcodec_feature_name("videoconvert"));
    }

    #[test]
    fn lazy_gstreamer_init_ranks_nvcodec_features_none_by_default() {
        if std::env::var_os("CHATTER_ALLOW_NVCODEC").as_deref() == Some(std::ffi::OsStr::new("1")) {
            return;
        }
        assert!(ensure_gstreamer_initialized());
        let registry = gstreamer::Registry::get();
        if let Some(plugin) = registry.find_plugin("nvcodec") {
            for feature in registry.features_by_plugin(&plugin.plugin_name()) {
                assert_eq!(
                    feature.rank(),
                    gstreamer::Rank::NONE,
                    "nvcodec feature {} must be ranked NONE by default",
                    feature.name()
                );
            }
        }
    }
}
