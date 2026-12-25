//! UnifiedPush JNI bridge.
//!
//! Once the user has picked a UnifiedPush distributor app (e.g. ntfy) in the
//! Activity's consent prompt (`MainActivity.maybeShowUnifiedPushPrompt`), that
//! app holds the single persistent push socket and delivers wakes to Chatter
//! through `UnifiedPushReceiver` (Kotlin), which calls these entry points. The
//! core then drops its own ntfy SSE socket (see `push_config.rs`), so the device
//! no longer pays the battery cost of a second persistent connection. With no
//! distributor installed none of this fires and the client keeps its own socket.
use std::time::Duration;

use jni::objects::{JClass, JString};

/// Bound on one server registration; Kotlin keeps a timed-out one pending.
const REGISTRATION_WAIT: Duration = Duration::from_secs(30);
/// Under the 10 s Android allows a foreground broadcast.
const WAKE_WAIT: Duration = Duration::from_secs(8);

/// The distributor handed us a new endpoint URL. Register it with the server so
/// wakes are POSTed there, and switch this device off its own SSE socket.
/// Blocks Kotlin's registration thread; true once the server accepted it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_UnifiedPushReceiver_nativeOnEndpoint(
    mut env: jni::EnvUnowned<'_>,
    _class: JClass,
    endpoint: JString,
) -> jni::sys::jboolean {
    env.with_env(|env| -> jni::errors::Result<_> {
        Ok((|| {
            let Ok(endpoint) = (endpoint).try_to_string(&env).map(String::from) else {
                tracing::warn!("nativeOnEndpoint: bad endpoint string");
                return false;
            };
            let Some(client) = crate::android_client() else {
                tracing::warn!("nativeOnEndpoint: core client not ready");
                return false;
            };
            registered(
                "endpoint registration",
                client.set_unified_push_endpoint(endpoint),
            )
        })())
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}

fn registered(
    operation: &'static str,
    request: impl Future<Output = Result<(), chatter_core::error::NetworkError>>,
) -> bool {
    match crate::rt_handle()
        .block_on(async { tokio::time::timeout(REGISTRATION_WAIT, request).await })
    {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            tracing::warn!(%error, operation, "UnifiedPush request failed");
            false
        }
        Err(_) => {
            tracing::warn!(operation, "UnifiedPush request timed out");
            false
        }
    }
}

/// The distributor delivered a wake. Run the same content-free catch-up as an
/// in-process SSE wake. Blocks the receiver's thread until it was started.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_UnifiedPushReceiver_nativeOnMessage(
    mut env: jni::EnvUnowned<'_>,
    _class: JClass,
) {
    env.with_env(|_env| -> jni::errors::Result<_> {
        if let Some(client) = crate::android_client() {
            let wake =
                crate::rt_handle().spawn(async move { client.on_unified_push_message().await });
            // Timing out drops the handle, which leaves the catch-up running.
            let _ =
                crate::rt_handle().block_on(async { tokio::time::timeout(WAKE_WAIT, wake).await });
        }
        Ok(())
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}

/// Whether Shield is on. False while the core is not up: Shield is never on in
/// a process that has not started it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_UnifiedPushReceiver_nativeShieldEnabled(
    mut env: jni::EnvUnowned<'_>,
    _class: JClass,
) -> jni::sys::jboolean {
    env.with_env(|_env| -> jni::errors::Result<_> {
        Ok(crate::android_client().is_some_and(|client| client.anon_mode_enabled()))
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}

/// The distributor unregistered this device, registration failed, or one saved
/// without the user's consent was unregistered. Clear the server endpoint and
/// this device's flag so the core's own socket comes back. Blocks Kotlin's
/// registration thread; false while the core is not up yet or if the server was
/// not reached, and Kotlin keeps the reset pending.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_chatter_client_UnifiedPushReceiver_nativeResetEndpoint(
    mut env: jni::EnvUnowned<'_>,
    _class: JClass,
) -> jni::sys::jboolean {
    env.with_env(|_env| -> jni::errors::Result<_> {
        let Some(client) = crate::android_client() else {
            return Ok(false);
        };
        Ok(registered("reset", client.disable_unified_push()))
    })
    .resolve::<jni::errors::LogErrorAndDefault>()
}
