//! Android clipboard via JNI.
//!
//! `arboard` (the desktop clipboard crate) has no Android backend, so every
//! Copy button in the app was compiled out on mobile behind
//! `#[cfg(any(target_os = "android", target_os = "ios"))]` and replaced with a
//! `tracing::warn!("Clipboard not supported on mobile")`. The friend-code button
//! then reported "Copied to clipboard!" to the user anyway — it had done nothing
//! (OPEN-ITEMS §112f).
//!
//! Copying matters here: the friend code IS the way you add someone, and the
//! safety number is what you compare out of band to verify a peer. So this uses
//! the framework `ClipboardManager` directly rather than removing the buttons.
//!
//! The Application context is enough for `CLIPBOARD_SERVICE` (no Activity
//! needed), and Slint's Android backend runs UI callbacks on the Java main
//! thread, which is where `setPrimaryClip` expects to be called.

use jni::objects::{JObject, JString, JValue};

use super::activity;

/// Put `text` on the system clipboard under `label`.
pub fn set_text(label: &str, text: &str) -> Result<(), String> {
    write_text(label, text, false)
}

/// Like [`set_text`], but marked sensitive: Android 13+ then masks it in the
/// copy preview, and clipboard histories that honour the flag skip it.
pub fn set_secret_text(label: &str, text: &str) -> Result<(), String> {
    write_text(label, text, true)
}

fn write_text(label: &str, text: &str, secret: bool) -> Result<(), String> {
    activity::with_jni_env(|env| {
        let ctx = ndk_context::android_context();
        let context = unsafe { JObject::from_raw(&env, ctx.context().cast()) };

        let service: JString = env
            .new_string("clipboard")
            .map_err(|e| format!("service name: {e}"))?;

        let manager = env
            .call_method(
                &context,
                jni::jni_str!("getSystemService"),
                jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(&service)],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("getSystemService(clipboard): {e}")
            })?
            .l()
            .map_err(|e| format!("manager cast: {e}"))?;

        let jlabel: JString = env.new_string(label).map_err(|e| format!("label: {e}"))?;
        let jtext: JString = env.new_string(text).map_err(|e| format!("text: {e}"))?;

        let clip = env
            .call_static_method(
                jni::jni_str!("android/content/ClipData"),
                jni::jni_str!("newPlainText"),
                jni::jni_sig!(
                    "(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"
                ),
                &[JValue::Object(&jlabel), JValue::Object(&jtext)],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("ClipData.newPlainText: {e}")
            })?
            .l()
            .map_err(|e| format!("clip cast: {e}"))?;

        if secret {
            mark_sensitive(env, &clip).map_err(|e| {
                activity::clear_exception(env);
                format!("mark clip sensitive: {e}")
            })?;
        }

        env.call_method(
            &manager,
            jni::jni_str!("setPrimaryClip"),
            jni::jni_sig!("(Landroid/content/ClipData;)V"),
            &[JValue::Object(&clip)],
        )
        .map_err(|e| {
            activity::clear_exception(env);
            format!("setPrimaryClip: {e}")
        })?;

        Ok(())
    })
}

/// `ClipDescription.EXTRA_IS_SENSITIVE`, by value: the constant is API 33, and
/// older versions ignore the extra.
fn mark_sensitive(env: &mut jni::Env, clip: &JObject) -> jni::errors::Result<()> {
    let extras = env.new_object(
        jni::jni_str!("android/os/PersistableBundle"),
        jni::jni_sig!("()V"),
        &[],
    )?;
    let key = env.new_string("android.content.extra.IS_SENSITIVE")?;
    env.call_method(
        &extras,
        jni::jni_str!("putBoolean"),
        jni::jni_sig!("(Ljava/lang/String;Z)V"),
        &[JValue::Object(&key), JValue::Bool(true)],
    )?;
    let description = env
        .call_method(
            clip,
            jni::jni_str!("getDescription"),
            jni::jni_sig!("()Landroid/content/ClipDescription;"),
            &[],
        )?
        .l()?;
    env.call_method(
        &description,
        jni::jni_str!("setExtras"),
        jni::jni_sig!("(Landroid/os/PersistableBundle;)V"),
        &[JValue::Object(&extras)],
    )?;
    Ok(())
}

/// Empty the clipboard. `clearPrimaryClip` is API 28; before that an empty clip
/// replaces the old one.
pub fn clear() -> Result<(), String> {
    let cleared = activity::with_jni_env(|env| {
        let ctx = ndk_context::android_context();
        let context = unsafe { JObject::from_raw(&env, ctx.context().cast()) };
        let sdk = env
            .get_static_field(
                jni::jni_str!("android/os/Build$VERSION"),
                jni::jni_str!("SDK_INT"),
                jni::jni_sig!("I"),
            )
            .and_then(|v| v.i())
            .map_err(|e| e.to_string())?;
        if sdk < 28 {
            return Ok(false);
        }
        let result = (|| -> jni::errors::Result<()> {
            let service = env.new_string("clipboard")?;
            let manager = env
                .call_method(
                    &context,
                    jni::jni_str!("getSystemService"),
                    jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[JValue::Object(&service)],
                )?
                .l()?;
            env.call_method(
                &manager,
                jni::jni_str!("clearPrimaryClip"),
                jni::jni_sig!("()V"),
                &[],
            )?;
            Ok(())
        })();
        if result.is_err() {
            activity::clear_exception(env);
        }
        result
            .map(|()| true)
            .map_err(|e| format!("clearPrimaryClip: {e}"))
    })?;
    if cleared { Ok(()) } else { set_text("", "") }
}

/// Read the system clipboard's primary text item, if any.
///
/// The Copy half of this module is useless without it: pasting a friend code is
/// how you act on one someone sent you, and the desktop path here shells out to
/// wl-paste / xclip / arboard, none of which exist on Android — so Paste logged
/// "no clipboard tool succeeded" and did nothing (OPEN-ITEMS §112f).
pub fn get_text() -> Result<Option<String>, String> {
    activity::with_jni_env(|env| {
        let ctx = ndk_context::android_context();
        let context = unsafe { JObject::from_raw(&env, ctx.context().cast()) };

        let service: JString = env
            .new_string("clipboard")
            .map_err(|e| format!("service name: {e}"))?;

        let manager = env
            .call_method(
                &context,
                jni::jni_str!("getSystemService"),
                jni::jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                &[JValue::Object(&service)],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("getSystemService(clipboard): {e}")
            })?
            .l()
            .map_err(|e| format!("manager cast: {e}"))?;

        let clip = env
            .call_method(
                &manager,
                jni::jni_str!("getPrimaryClip"),
                jni::jni_sig!("()Landroid/content/ClipData;"),
                &[],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("getPrimaryClip: {e}")
            })?
            .l()
            .map_err(|e| format!("clip cast: {e}"))?;

        if clip.is_null() {
            return Ok(None);
        }

        let count = env
            .call_method(
                &clip,
                jni::jni_str!("getItemCount"),
                jni::jni_sig!("()I"),
                &[],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("getItemCount: {e}")
            })?
            .i()
            .map_err(|e| format!("count cast: {e}"))?;
        if count <= 0 {
            return Ok(None);
        }

        let item = env
            .call_method(
                &clip,
                jni::jni_str!("getItemAt"),
                jni::jni_sig!("(I)Landroid/content/ClipData$Item;"),
                &[JValue::Int(0)],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("getItemAt: {e}")
            })?
            .l()
            .map_err(|e| format!("item cast: {e}"))?;

        // coerceToText rather than getText: it also renders a URI/intent item as
        // text, which is what a code pasted from another app may arrive as.
        let text = env
            .call_method(
                &item,
                jni::jni_str!("coerceToText"),
                jni::jni_sig!("(Landroid/content/Context;)Ljava/lang/CharSequence;"),
                &[JValue::Object(&context)],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("coerceToText: {e}")
            })?
            .l()
            .map_err(|e| format!("text cast: {e}"))?;

        if text.is_null() {
            return Ok(None);
        }

        let s = env
            .call_method(
                &text,
                jni::jni_str!("toString"),
                jni::jni_sig!("()Ljava/lang/String;"),
                &[],
            )
            .map_err(|e| {
                activity::clear_exception(env);
                format!("toString: {e}")
            })?
            .l()
            .map_err(|e| format!("string cast: {e}"))?;

        let out: String = (env.cast_local::<JString>(s).map_err(|e| e.to_string())?)
            .try_to_string(&env)
            .map_err(|e| format!("get_string: {e}"))?
            .into();
        Ok(Some(out))
    })
}
