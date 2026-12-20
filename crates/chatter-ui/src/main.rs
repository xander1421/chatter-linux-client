//! Chatter Client - Desktop Entry Point

fn main() {
    // Configure glibc malloc arenas and return thresholds BEFORE spawning the
    // Tokio thread pool or initializing Skia/SQLCipher/WebRTC/GStreamer.
    chatter_ui::configure_allocator_for_desktop();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(8)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("Failed to create Tokio runtime: {err}");
            std::process::exit(1);
        }
    };

    runtime.block_on(async {
        // The Slint event loop runs inside this one block_on poll and never
        // returns to tokio, so the cooperative budget would never be reset: after
        // ~128 tokio operations on the UI thread (e.g. the call-orchestrator wait
        // loop's 200 ms sleeps before login), every tokio poll there yields and
        // wakes itself at once, and the event loop spins at 100% CPU.
        tokio::task::unconstrained(chatter_ui::app_main()).await;
    });
}
