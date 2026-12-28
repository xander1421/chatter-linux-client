package com.chatter.client

import android.app.NotificationManager
import android.app.UiModeManager
import android.app.KeyguardManager
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.drawable.ColorDrawable
import android.net.Uri
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.os.Trace
import android.media.projection.MediaProjectionManager
import android.provider.OpenableColumns
import android.provider.Settings
import android.text.Selection
import android.util.Log
import android.widget.Toast
import android.view.ActionMode
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.View
import android.view.ViewGroup
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.core.content.ContextCompat
import androidx.core.content.IntentCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import com.google.androidgamesdk.GameActivity
import com.google.androidgamesdk.ChatterTextInputGate
import java.io.File
import java.nio.file.Files
import java.util.concurrent.Executors

/**
 * GameActivity host for the Slint/Rust client.
 *
 * The native side (`android_main`, GameActivity glue) lives in
 * `libchatter_ui.so`, loaded via the `android.app.lib_name` manifest meta-data.
 * This subclass hosts the OS-facing bridges that Slint/Rust can't do directly,
 * surfacing results back to Rust over JNI. The Rust side reaches *into* Android
 * (e.g. notifications) via `ndk-context`; Android reaches *back* via the
 * `native…` methods declared here.
 */
class MainActivity : GameActivity() {
    private var pendingScreenShareToken = 0L
    private external fun nativeOnScreenShareDenied(token: Long)
    private val screenShareConsent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val token = pendingScreenShareToken
        pendingScreenShareToken = 0L
        if (token == 0L) return@registerForActivityResult
        if (result.resultCode == RESULT_OK && result.data != null) {
            try {
                ScreenShareService.start(this, token, result.resultCode, result.data!!)
            } catch (error: Exception) {
                Log.e("ScreenShare", "Foreground service start failed", error)
                nativeOnScreenShareDenied(token)
            }
        } else {
            nativeOnScreenShareDenied(token)
        }
    }

    @Suppress("unused")
    fun startScreenShare(token: Long) {
        runOnUiThread {
            if (pendingScreenShareToken != 0L) nativeOnScreenShareDenied(pendingScreenShareToken)
            pendingScreenShareToken = token
            try {
                val manager = getSystemService(MediaProjectionManager::class.java)
                screenShareConsent.launch(manager.createScreenCaptureIntent())
            } catch (error: Exception) {
                pendingScreenShareToken = 0L
                Log.e("ScreenShare", "Consent request failed", error)
                nativeOnScreenShareDenied(token)
            }
        }
    }

    @Suppress("unused")
    fun stopScreenShare(token: Long) {
        runOnUiThread {
            if (pendingScreenShareToken == token) {
                pendingScreenShareToken = 0L
                nativeOnScreenShareDenied(token)
            }
            ScreenShareService.stop(this)
        }
    }

    private var secureScreenRequested = false
    private var activityResumed = false
    private var messagingServiceRequested: Boolean? = null
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    private external fun nativeNetworkChanged(available: Boolean)

    @Suppress("unused")
    fun isUpdateNetworkMetered(): Boolean {
        val manager = getSystemService(android.content.Context.CONNECTIVITY_SERVICE)
            as android.net.ConnectivityManager
        return manager.isActiveNetworkMetered
    }

    @Suppress("unused")
    fun isPlayInstalled(): Boolean = UpdateInstaller.isPlayInstalled(this)

    @Suppress("unused")
    fun installVerifiedUpdate(path: String, versionCode: Long): Boolean =
        UpdateInstaller.start(this, path, versionCode)

    @Suppress("unused")
    fun beginViewerMediaExport(name: String, mime: String, copy: Boolean): LongArray? =
        ViewerMediaExport.begin(this, name, mime, copy)

    @Suppress("unused")
    fun beginViewerPdfExport(name: String, mime: String, copy: Boolean): LongArray? =
        ViewerMediaExport.begin(this, name, mime, copy, pdf = true)

    @Suppress("unused")
    @androidx.annotation.Keep
    fun clearViewerSession(revision: Long): Boolean =
        ViewerMediaExport.sessionChanged(this, revision)

    fun finishViewerMediaExport(token: Long, success: Boolean): Boolean =
        ViewerMediaExport.finish(this, token, success)

    @Suppress("unused")
    @androidx.annotation.Keep
    fun loadViewerPdf(bytes: ByteArray): LongArray? = ViewerPdfRenderer.load(this, bytes)

    @Suppress("unused")
    @androidx.annotation.Keep
    fun renderViewerPdfPage(token: Long, page: Int): ByteArray? = ViewerPdfRenderer.render(this, token, page)

    @Suppress("unused")
    @androidx.annotation.Keep
    fun closeViewerPdf(token: Long) = ViewerPdfRenderer.close(token)

    @Suppress("unused")
    fun openViewerDownloads() {
        runOnUiThread {
            try { ViewerMediaExport.openDownloads(this) }
            catch (_: Exception) { android.widget.Toast.makeText(this, "Downloads unavailable", android.widget.Toast.LENGTH_SHORT).show() }
        }
    }


    // Friend-code "Share my code": hand the code to the OS share sheet so it
    // can go into any app. Plain text only; the code is not a secret.
    fun shareText(value: String) {
        runOnUiThread {
            try {
                val send = Intent(Intent.ACTION_SEND).apply {
                    type = "text/plain"
                    putExtra(Intent.EXTRA_TEXT, value)
                }
                startActivity(Intent.createChooser(send, null))
            } catch (_: Exception) {
                android.widget.Toast.makeText(this, "Nothing to share to", android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }

    // Called only after an explicit tap; duplicate validation at the native edge.
    fun openWebLink(value: String) {
        runOnUiThread {
            try {
                val uri = Uri.parse(value)
                if ((uri.scheme != "https" && uri.scheme != "http") || uri.host.isNullOrEmpty()
                    || uri.userInfo != null || value.any { it.isWhitespace() || it.isISOControl() || it == '\\' }) return@runOnUiThread
                startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
            } catch (_: Exception) {
                android.widget.Toast.makeText(this, "Unable to open browser", android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }

    fun showVideoError() {
        runOnUiThread { android.widget.Toast.makeText(this, "Unable to play this video", android.widget.Toast.LENGTH_LONG).show() }
    }

    private external fun nativeVideoTokenIsCurrent(token: Long): Boolean

    fun playVideo(token: Long, label: String, secure: Boolean) {
        runOnUiThread {
            try {
                if (!nativeVideoTokenIsCurrent(token)) return@runOnUiThread
                startActivity(Intent(this, VideoPlaybackActivity::class.java)
                    .putExtra("video-token", token).putExtra("video-title", label)
                    .putExtra("video-secure", secure))
            } catch (_: Exception) {
                nativeReleasePendingVideo(token)
                android.widget.Toast.makeText(this, "Unable to open video player", android.widget.Toast.LENGTH_SHORT).show()
            }
        }
    }
    private external fun nativeReleasePendingVideo(token: Long)

    // Explicit debug-launch experiment; never enabled by a production Intent.
    private var diagnosticUnbufferedTouch = false

    override fun onCreate(savedInstanceState: Bundle?) {
        diagnosticUnbufferedTouch =
            (applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0 &&
            intent.getBooleanExtra("chatter_unbuffered_touch", false)
        // Samsung may prelaunch this Activity before BOOT_COMPLETED without
        // creating a usable window. Preserve the durable account marker until
        // Rust restores the session; the default Kotlin false is not sign-out.
        messagingSignedIn = MessagingService.wasSignedIn(this)
        messagingBackground = true
        ViewerMediaExport.startup(this)
        ViewerPdfRenderer.startup(this)
        sweepLeftoverCopies()
        // Until Slint's first frame the window background is all there is.
        // themes.xml resolves it from the SYSTEM night mode, so a Light app on
        // a dark phone launched on ~1.4 s of black. Paint the app's own theme,
        // mirrored here by setThemeMode, before anything draws.
        val background = themeBackground()
        window.setBackgroundDrawable(ColorDrawable(background))
        super.onCreate(savedInstanceState)
        // The window background never shows over GameActivity's SurfaceView:
        // it punches a hole in the window, and the empty surface behind it is
        // black until Slint's first frame (~1.7 s on the S9, after app_init).
        // Cover it in the theme colour until Rust reports that frame
        // (firstFrameDrawn); the timeout guarantees a missed report can never
        // leave the app hidden behind the cover.
        launchCover?.setBackgroundColor(background)
        Handler(Looper.getMainLooper()).postDelayed({ firstFrameDrawn() }, LAUNCH_COVER_TIMEOUT_MS)
        // Slint paints the theme background under the system bars, which
        // themes.xml makes transparent. Android 10+ would lay a grey contrast
        // scrim over a transparent bar; the theme background is the contrast.
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            window.isStatusBarContrastEnforced = false
            window.isNavigationBarContrastEnforced = false
        }
        // Hand the Activity to Rust. ndk-context only exposes the Application,
        // which lacks our Activity methods (launchFilePicker, requestPermissions),
        // so Rust holds a GlobalRef to `this` for JNI callbacks. super.onCreate
        // has loaded libchatter_ui by now (android.app.lib_name), so the native
        // symbol resolves.
        nativeRegisterActivity()
        val connectivity = getSystemService(android.content.Context.CONNECTIVITY_SERVICE)
            as ConnectivityManager
        val callback = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                nativeNetworkChanged(true)
            }

            override fun onLost(network: Network) {
                nativeNetworkChanged(false)
            }
        }
        connectivity.registerDefaultNetworkCallback(callback)
        networkCallback = callback
        dispatchMessageNotification(intent)
        // Wire the JavaVM into libwebrtc from the Java main thread so its
        // FindClass for the bundled livekit.org.webrtc classes resolves via the
        // app classloader. Doing this from Rust's native thread fails.
        nativeInitWebrtc()
        dispatchCallNotification(intent)
        // Restored after process death, the launch intent is the old share.
        if (savedInstanceState == null) dispatchShare(intent)
    }

    /**
     * Drop the plaintext picker and backup copies an earlier process left behind.
     * Listed before this process can create its own; only the deletion is deferred.
     */
    private fun sweepLeftoverCopies() {
        if (leftoversSwept) return
        leftoversSwept = true
        val leftovers = leftoverCopies(cacheDir)
        if (leftovers.isEmpty()) return
        Thread({ leftovers.forEach { it.deleteRecursively() } }, "ChatterCacheSweep").start()
    }

    override fun onDestroy() {
        activeQrScanner?.cancel()
        cameraRequestGeneration++
        if (pendingScreenShareToken != 0L) {
            val token = pendingScreenShareToken
            pendingScreenShareToken = 0L
            nativeOnScreenShareDenied(token)
        }
        cameraAnalysis?.let { analysis ->
            analysis.clearAnalyzer()
            cameraProvider?.unbind(analysis)
        }
        cameraAnalysis = null
        cameraProvider = null
        cameraExecutor.shutdown()
        synchronized(filePickerRequest) {
            pickerDestroyed = true
            val cancelledPick = filePickerRequest.getAndSet(0)
            if (cancelledPick != 0L) nativeOnFilesPicked(cancelledPick, emptyArray())
            // A chooser still open cannot answer the waiting backup any more.
            nativeOnBackupDestination(false)
            nativeOnBackupDocument("")
        }
        pickerCopies.shutdown()
        // A capture abandoned by Activity teardown leaves only a purgeable cache
        // temp; drop it eagerly rather than wait for the OS to clear the cache.
        clearPendingCapture()
        networkCallback?.let { callback ->
            val connectivity = getSystemService(android.content.Context.CONNECTIVITY_SERVICE)
                as ConnectivityManager
            connectivity.unregisterNetworkCallback(callback)
        }
        networkCallback = null
        for (request in runtimePermissionRequests.cancelAll()) {
            nativeOnPermissionsResult(request.id, emptyArray(), emptyArray())
        }
        window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        // CallAudioRouter is process-scoped on applicationContext: keep an active
        // call alive across config-change recreation, but release audio focus,
        // receivers, wakelocks and CallMediaService when finishing (or when idle).
        when (callAudioActionOnDestroy(isFinishing, isChangingConfigurations, callAudio.isActive())) {
            CallAudioDestroyAction.STOP_ROUTER -> callAudio.stopImmediate()
            CallAudioDestroyAction.STOP_IDLE_SERVICE -> CallMediaService.stop(applicationContext)
            CallAudioDestroyAction.KEEP_ACTIVE -> Unit
        }
        nativeClearActivity()
        super.onDestroy()
    }

    /**
     * Opt every view out of Android's default focus highlight.
     *
     * GameActivity requests focus on its full-screen SurfaceView on every window
     * focus gain (and Slint's helper adds a full-screen input View). If the
     * window is not in touch mode at that moment (the device's last input was
     * not a touch — our best explanation for why it was intermittent) View paints `selectableItemBackground`
     * (the theme's translucent white ripple) over its whole bounds, into the
     * window's HWUI layer, which sits ABOVE the SurfaceView Slint renders into:
     * a uniform grey veil over the app. View only re-evaluates that highlight in
     * onFocusChanged, and these views are focusable in touch mode so a tap never
     * takes their focus away, so the veil stayed until the process died. No view
     * here draws anything of its own; Slint draws focus itself.
     *
     * Runs for setContentView (GameActivity's surface) and addContentView
     * (Slint's input view) alike — AppCompat forwards both here.
     */
    override fun onContentChanged() {
        super.onContentChanged()
        disableFocusHighlight(window.decorView)
    }

    private fun disableFocusHighlight(view: View) {
        view.defaultFocusHighlightEnabled = false
        if (view is ViewGroup) {
            for (i in 0 until view.childCount) disableFocusHighlight(view.getChildAt(i))
        }
    }

    /**
     * Called from Rust (JNI) whenever core's screen protection decision changes.
     * FLAG_SECURE blanks the window — and the SurfaceView Slint draws into,
     * which is its child layer — in screenshots, screen recordings, casting and
     * the recents thumbnail. Signal does the same for its recovery material.
     */
    @Suppress("unused")
    fun setSecure(secure: Boolean) {
        runOnUiThread {
            secureScreenRequested = secure
            applySecureScreen()
        }
    }

    private fun applySecureScreen() {
        val wasSecure = (window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE) != 0
        if (wasSecure != secureScreenRequested) {
            if (secureScreenRequested) window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
            else window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
            android.util.Log.d("ChatterScreen", "FLAG_SECURE ${if (secureScreenRequested) "set" else "cleared"}")
        }
        activeQrScanner?.mirrorSecure()
    }

    /**
     * Called from Rust (JNI) to dispatch haptic feedback on the UI thread
     * without blocking `android_main` on VibratorService Binder IPC.
     */
    @Suppress("unused")
    fun performHaptic(effect: Int) {
        runOnUiThread {
            window.decorView.performHapticFeedback(effect)
        }
    }

    /** Ask Android to keep Shield's Tor network access available during Doze.
     * The user controls this exemption; a denial leaves Tor fail-closed.
     */
    @Suppress("unused")
    fun requestShieldBackgroundNetwork() {
        runOnUiThread {
            val power = getSystemService(PowerManager::class.java)
            if (power?.isIgnoringBatteryOptimizations(packageName) == true) {
                Log.i("ChatterShield", "Background network exemption active")
                return@runOnUiThread
            }
            try {
                Log.i("ChatterShield", "Requesting background network exemption")
                startActivity(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                    data = Uri.parse("package:$packageName")
                })
            } catch (_: Exception) {
                Log.w("ChatterShield", "Background network exemption request unavailable")
            }
        }
    }

    /**
     * Called from Rust (JNI) whenever the app's palette changes. The app draws
     * edge-to-edge, so the status/nav bar icons sit on Slint's background: they
     * must be dark on the light palette or they vanish. WindowCompat handles
     * the pre-API-30 flags (the S9 is API 29).
     */
    @Suppress("unused")
    fun setLightSystemBars(light: Boolean) {
        runOnUiThread {
            val controller = WindowCompat.getInsetsController(window, window.decorView)
            controller.isAppearanceLightStatusBars = light
            controller.isAppearanceLightNavigationBars = light
        }
    }

    /**
     * Called from Rust (JNI) with Settings › Appearance › Theme ("system",
     * "light", "dark") at startup and on every change. Only onCreate reads it,
     * before the native side is up.
     */
    @Suppress("unused")
    fun setThemeMode(mode: String) {
        getSharedPreferences(THEME_PREFS, MODE_PRIVATE).edit().putString(THEME_MODE, mode).apply()
        // API 31+: the system draws its starting window from the app's night
        // mode, before onCreate runs at all. Persisted by the system; uiMode is
        // in the manifest's configChanges, so this does not recreate us.
        // Below 31 the starting window follows the SYSTEM night mode and no
        // app setting can reach it; accepted, as Signal does (OPEN-ITEMS §124).
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            getSystemService(UiModeManager::class.java).setApplicationNightMode(
                when (mode) {
                    "light" -> UiModeManager.MODE_NIGHT_NO
                    "dark" -> UiModeManager.MODE_NIGHT_YES
                    else -> UiModeManager.MODE_NIGHT_AUTO
                }
            )
        }
    }

    /** The SurfaceView Slint draws into, covered until its first frame. */
    private lateinit var slintSurface: View
    private var launchCover: View? = null
    private var callCoverId: String? = null

    /** Called from Rust (JNI) after Slint's first frame; idempotent. */
    @Suppress("unused")
    fun firstFrameDrawn() {
        runOnUiThread {
            if (callCoverId == null) launchCover?.background = null
            launchCover = null
        }
    }

    /** colors.xml's window_background for the mirrored theme; System = uiMode. */
    private fun themeBackground(): Int {
        val night = when (getSharedPreferences(THEME_PREFS, MODE_PRIVATE).getString(THEME_MODE, "system")) {
            "light" -> Configuration.UI_MODE_NIGHT_NO
            "dark" -> Configuration.UI_MODE_NIGHT_YES
            else -> resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK
        }
        val config = Configuration(resources.configuration)
        config.uiMode = (config.uiMode and Configuration.UI_MODE_NIGHT_MASK.inv()) or night
        return createConfigurationContext(config).getColor(R.color.window_background)
    }

    // --- Call audio routing (earpiece / speaker / headset) -------------------
    // Called from Rust (JNI, platform/android/audio_route.rs); CallAudioRouter
    // is process-scoped on applicationContext and hops to the main looper itself.
    private val callAudio: CallAudioRouter
        get() = CallAudioRouter.getInstance(applicationContext)

    @Suppress("unused")
    fun startCallAudio() {
        // A call is active: keep the screen lit so the display never times out
        // as if idle mid-call (the whole call for video; for audio the earpiece
        // proximity lock in CallAudioRouter still blanks the screen at the ear
        // and FLAG_KEEP_SCREEN_ON is ignored while it is held). Window flags must be
        // set on the UI thread; callAudio.start() hops to the main looper itself.
        runOnUiThread { window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON) }
        callAudio.start()
    }

    @Suppress("unused")
    fun stopCallAudio() {
        // The call ended: let the display resume its normal idle timeout.
        runOnUiThread { window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON) }
        callAudio.stop()
    }

    @Suppress("unused")
    fun applyCommunicationDevice(key: String) = callAudio.applyDevice(key)

    /** Implemented in Rust. Initializes libwebrtc with the app's JavaVM. */
    private external fun nativeInitWebrtc()

    /**
     * The incoming-call notification's Accept button is an activity PendingIntent
     * (a broadcast receiver can't reliably foreground on Android 14+). When it
     * fires while we're already running, onNewIntent delivers it here; route the
     * accept into Rust, which runs the in-app accept flow. Activity recreation
     * lands in onCreate before the native window exists, so Rust queues the
     * authenticated action until that window is registered.
     */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        dispatchMessageNotification(intent)
        dispatchCallNotification(intent)
        dispatchShare(intent)
    }

    /**
     * Share-sheet intake (ACTION_SEND / SEND_MULTIPLE from any app). The intent
     * is public and untrusted: it is data for the user to place in a chat they
     * choose, never consent to send. Only content:// streams are read — a
     * file:// URI would make us copy our own private files for the sender — and
     * never our own FileProvider. Files are copied to cacheDir/picked exactly
     * like a picker selection, so Rust stages and cleans them the same way.
     */
    private fun dispatchShare(intent: Intent) {
        if ((intent.action == Intent.ACTION_SEND || intent.action == Intent.ACTION_SEND_MULTIPLE)
            && deferCallWindowRoute()) return
        val action = intent.action
        if (action != Intent.ACTION_SEND && action != Intent.ACTION_SEND_MULTIPLE) return
        // Consume it: onNewIntent/setIntent and recreation must not re-share.
        intent.action = null
        if (pickerDestroyed || (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0) return
        try {
            val text = capShareText(intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString().orEmpty())
            val streams = if (action == Intent.ACTION_SEND_MULTIPLE) {
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            } else {
                listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            }
            val own = "$packageName.viewer-media"
            val uris = streams
                .filter { it.scheme == "content" && it.authority != own }
                .take(SHARE_MAX_FILES)
            if (text.isEmpty() && uris.isEmpty()) return
            // Set when the user tapped one of our Direct Share chats. Public
            // input like the rest: Rust accepts only an opaque key that resolves
            // to a chat of this account, otherwise it shows the picker.
            val shortcutId = intent.getStringExtra(ShortcutManagerCompat.EXTRA_SHORTCUT_ID).orEmpty().take(64)
            pickerCopies.execute {
                // One byte budget for the whole share: the copy runs before the
                // user has chosen anything, so a sender must not be able to make
                // us write without bound.
                var budget = SHARE_MAX_BYTES
                val paths = uris.mapNotNull { uri ->
                    copyToCache(uri, budget)?.also { budget -= File(it).length() }
                }
                val failed = uris.size - paths.size
                // Same teardown guard as deliverPickedUris: a copy that outlives
                // the Activity must not be offered on a later launch.
                val delivered = synchronized(filePickerRequest) {
                    // Nothing usable arrived: no picker over an empty share.
                    if (pickerDestroyed || (text.isEmpty() && paths.isEmpty())) false else {
                        nativeShareReceived(text, paths.toTypedArray(), shortcutId)
                        true
                    }
                }
                if (!delivered) paths.forEach { path ->
                    val file = File(path)
                    file.delete()
                    file.parentFile?.delete()
                }
                if (failed > 0) runOnUiThread {
                    if (!pickerDestroyed) Toast.makeText(
                        this,
                        if (failed == 1) "Couldn't read that file" else "Couldn't read $failed files",
                        Toast.LENGTH_SHORT,
                    ).show()
                }
            }
        } catch (_: RuntimeException) {
            // Malformed public extras (or a shut-down executor) drop the share.
        }
    }

    /**
     * Cap shared text at [SHARE_TEXT_MAX] UTF-16 units without splitting a
     * surrogate pair: a lone surrogate is not a valid string across JNI and
     * would silently drop the whole text.
     */
    private fun capShareText(text: String): String {
        if (text.length <= SHARE_TEXT_MAX) return text
        val cut = text.take(SHARE_TEXT_MAX)
        return if (cut.last().isHighSurrogate()) cut.dropLast(1) else cut
    }

    private external fun nativeShareReceived(text: String, paths: Array<String>, shortcutId: String)

    /**
     * Called by Rust: the chats core allows in the system share sheet (empty
     * removes them). False when Android refused, so Rust retries.
     */
    fun setShareTargets(keys: Array<String>, labels: Array<String>): Boolean =
        ShareTargets.publish(this, keys, labels)

    private fun dispatchCallNotification(intent: Intent) {
        // Public launcher intents are untrusted. The action is routing only;
        // the native boundary authenticates and consumes the random capability
        // before notification cancellation or any call/UI effects.
        val action = intent.action ?: return
        if (action != "com.chatter.client.CALL_ACCEPT" &&
            action != "com.chatter.client.CALL_OPEN" &&
            action != "com.chatter.client.CALL_FULL_SCREEN") return
        try {
            val callId = intent.getStringExtra("incoming_call_id") ?: return
            val capability = intent.getStringExtra("call_notification_capability") ?: return
            if (callId.isEmpty() || capability.isEmpty()) return
            when (action) {
                "com.chatter.client.CALL_ACCEPT" -> {
                    if (!intent.getBooleanExtra("auto_accept", false)) return
                    nativeAcceptIncomingCall(callId, capability)
                }
                else -> {
                    if (intent.getBooleanExtra("auto_accept", false)) return
                    nativeShowIncomingCall(callId, action, capability)
                }
            }
        } catch (_: RuntimeException) {
            // Malformed public extras are neither consent nor a reason to crash.
        }
    }

    private var lockScreenCallId: String? = null
    private var callUnlockPending = false

    // Rust installs the call-only surface before asking Android to show it.
    @androidx.annotation.Keep
    fun showVerifiedCallWindow(callId: String) {
        runOnUiThread {
            lockScreenCallId = callId
            callUnlockPending = false
            if (getSystemService(KeyguardManager::class.java)?.isKeyguardLocked != false) {
                // Cover the previously submitted frame before revealing the window.
                callCoverId = callId
                slintSurface.setBackgroundColor(themeBackground())
                getSystemService(android.view.inputmethod.InputMethodManager::class.java)
                    ?.hideSoftInputFromWindow(slintSurface.windowToken, 0)
                setIncomingCallWindow(true)
            } else {
                finishCallWindow(callId, false)
            }
        }
    }

    @androidx.annotation.Keep
    fun verifiedCallFrameDrawn(callId: String) {
        runOnUiThread { removeCallCover(callId) }
    }

    private fun removeCallCover(callId: String) {
        if (callCoverId != callId) return
        callCoverId = null
        if (launchCover == null) slintSurface.background = null
    }

    @androidx.annotation.Keep
    fun clearIncomingCallWindow(callId: String) {
        runOnUiThread {
            if (lockScreenCallId == callId) finishCallWindow(callId, false)
            else nativeCallWindowCleared(callId, false)
        }
    }

    @androidx.annotation.Keep
    fun requestCallWindowUnlock(callId: String) {
        runOnUiThread {
            if (lockScreenCallId != callId || callUnlockPending) return@runOnUiThread
            val keyguard = getSystemService(KeyguardManager::class.java) ?: return@runOnUiThread
            if (!keyguard.isKeyguardLocked) {
                finishCallWindow(callId, true)
                return@runOnUiThread
            }
            callUnlockPending = true
            keyguard.requestDismissKeyguard(this, object : KeyguardManager.KeyguardDismissCallback() {
                override fun onDismissSucceeded() {
                    if (lockScreenCallId == callId) finishCallWindow(callId, true)
                }
                override fun onDismissCancelled() {
                    if (lockScreenCallId == callId) callUnlockPending = false
                }
                override fun onDismissError() {
                    if (lockScreenCallId == callId) callUnlockPending = false
                }
            })
        }
    }

    private fun finishCallWindow(callId: String, navigate: Boolean) {
        if (lockScreenCallId != callId) return
        // Drop the Android flags before allowing Slint to reveal normal routes.
        setIncomingCallWindow(false)
        removeCallCover(callId)
        lockScreenCallId = null
        callUnlockPending = false
        nativeCallWindowCleared(callId, navigate)
        if (navigate) {
            if (intent.action == "com.chatter.client.MESSAGE_OPEN") dispatchMessageNotification(intent)
            dispatchShare(intent)
        }
    }

    private fun setIncomingCallWindow(show: Boolean) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
            setShowWhenLocked(show)
            setTurnScreenOn(show)
        } else {
            @Suppress("DEPRECATION")
            val flags = WindowManager.LayoutParams.FLAG_SHOW_WHEN_LOCKED or
                WindowManager.LayoutParams.FLAG_TURN_SCREEN_ON
            if (show) window.addFlags(flags) else window.clearFlags(flags)
        }
    }

    private fun deferCallWindowRoute(): Boolean {
        val callId = lockScreenCallId ?: return false
        requestCallWindowUnlock(callId)
        return true
    }

    private fun dispatchMessageNotification(intent: Intent) {
        if (intent.action != "com.chatter.client.MESSAGE_OPEN") {
            nativeNotificationOpened("")
            return
        }
        // A notification opened from the lock screen can reach onCreate or
        // onNewIntent before unlock. Keep its key until onResume can route it.
        if (deferCallWindowRoute() || getSystemService(KeyguardManager::class.java)?.isDeviceLocked == true) return
        try {
            val key = intent.getStringExtra("notification_conversation_key") ?: ""
            if (key.isEmpty() || (key.length == 48 && key.all { it in '0'..'9' || it in 'a'..'f' })) {
                nativeNotificationOpened(key)
            }
        } catch (_: RuntimeException) {
            // Public launcher extras are untrusted.
        }
        intent.action = null
    }

    private external fun nativeNotificationOpened(key: String)

    /** Called by core after login/start and before sign-out teardown. */
    /**
     * Duress wipe, platform half (Rust already destroyed the keys and deleted
     * the app's files): stop the messaging service, leave the push distributor,
     * remove every posted notification, share target, exported or cached
     * plaintext copy and SharedPreferences file, then relaunch into a fresh
     * start. Rust ends this process right after this returns.
     */
    fun wipeAndRestart(): Boolean {
        // One refused step must not keep the later ones from running.
        fun step(name: String, action: () -> Unit) {
            try { action() } catch (error: Exception) {
                Log.w("ChatterWipe", "$name failed: ${error.javaClass.simpleName}")
            }
        }
        step("messaging") { MessagingService.stop(this) }
        step("notifications") {
            (getSystemService(NOTIFICATION_SERVICE) as android.app.NotificationManager).cancelAll()
        }
        // Needs the connector's saved distributor and token, so before shared_prefs.
        step("push") { UnifiedPushReceiver.disable(this) }
        // Revokes URI grants and clears our clipboard item, so before the cache.
        step("exports") { ViewerMediaExport.sessionChanged(this, -1) }
        step("cache") { cacheDir.listFiles()?.forEach { it.deleteRecursively() } }
        step("downloads") {
            getExternalFilesDir(android.os.Environment.DIRECTORY_DOWNLOADS)
                ?.let { File(it, "Chatter").deleteRecursively() }
        }
        step("share targets") { ShareTargets.publish(this, emptyArray(), emptyArray()) }
        java.io.File(applicationInfo.dataDir, "shared_prefs").listFiles()?.forEach { file ->
            deleteSharedPreferences(file.name.removeSuffix(".xml"))
        }
        startActivity(Intent.makeRestartActivityTask(android.content.ComponentName(this, MainActivity::class.java)))
        return true
    }

    fun setMessagingSignedIn(signedIn: Boolean) {
        runOnUiThread {
            MessagingService.setSignedIn(this, signedIn)
            messagingSignedIn = signedIn
            updateMessagingService()
            maybeShowUnifiedPushPrompt()
        }
    }

    private fun updateMessagingService() {
        MessagingService.appVisible = !messagingBackground
        val shouldRun = messagingSignedIn && messagingBackground
        if (messagingServiceRequested == shouldRun) return
        messagingServiceRequested = shouldRun
        if (shouldRun) {
            MessagingService.start(this)
        } else {
            MessagingService.stop(this)
        }
    }

    fun startVoiceRecordingService(): Long = VoiceRecordingService.start(this)
    fun voiceRecordingServiceStatus(token: Long): Int = VoiceRecordingService.status(token)
    fun stopVoiceRecordingService(token: Long) = VoiceRecordingService.stop(this, token)

    override fun onPause() {
        // Start while the Activity still has foreground-start eligibility.
        activityResumed = false
        // The UnifiedPush prompt waits for core to report the app unlocked again
        // after this pause (App Lock may engage while away).
        unifiedPushPrompt = null
        unifiedPushDialog?.dismiss()
        messagingBackground = true
        meshScan.visible = false
        nativeSetAppVisible(false)
        updateMessagingService()
        super.onPause()
    }

    override fun onResume() {
        super.onResume()
        activityResumed = true
        refreshSystemMotion()
        if (callAudio.isActive()) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
        callAudio.retryMediaService()
        applySecureScreen()
        refreshFullScreenCallState()
        maybeShowFullScreenCallPrompt()
        maybeShowUnifiedPushPrompt()
        // A prelaunched Activity can be resumed without ever gaining focus.
        updateAppVisibility(window.decorView.hasWindowFocus())
        if (intent.action == "com.chatter.client.MESSAGE_OPEN") dispatchMessageNotification(intent)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus && activityResumed) {
            refreshSystemMotion()
            refreshFullScreenCallState()
            maybeShowFullScreenCallPrompt()
            maybeShowUnifiedPushPrompt()
        }
        updateAppVisibility(hasFocus)
    }

    private fun refreshSystemMotion() {
        val scale = android.provider.Settings.Global.getFloat(
            contentResolver, android.provider.Settings.Global.ANIMATOR_DURATION_SCALE, 1f
        )
        nativeSystemReduceMotion(scale == 0f)
    }

    private external fun nativeSystemReduceMotion(reduce: Boolean)

    private fun updateAppVisibility(hasFocus: Boolean) {
        val visible = activityResumed && (hasFocus || fullScreenCallDialog?.isShowing == true ||
            unifiedPushDialog?.isShowing == true)
        messagingBackground = !visible
        meshScan.visible = visible
        nativeSetAppVisible(visible)
        updateMessagingService()
    }

    /** The focused window, rather than Activity creation, controls inbox resume. */
    private external fun nativeSetAppVisible(visible: Boolean)

    /** Implemented in Rust. Stores a GlobalRef to this Activity. */
    private external fun nativeRegisterActivity()

    /** Implemented in Rust. Releases this Activity if it is still the JNI target. */
    private external fun nativeClearActivity()

    /** Implemented in Rust. Runs the in-app accept flow for an incoming call. */
    private external fun nativeAcceptIncomingCall(callId: String, capability: String)

    /** Implemented in Rust. Re-shows a ringing call's screen that Back hid. */
    private external fun nativeShowIncomingCall(callId: String, action: String, capability: String)

    private external fun nativeCallWindowCleared(callId: String, navigate: Boolean)

    /** Called from Rust (JNI, any thread): Slint's state for the IME's field. UTF-16 offsets. */
    @Suppress("unused")
    fun textInputPush(text: String, selStart: Int, selEnd: Int, compStart: Int, compEnd: Int, owner: Long, generation: Long) =
        ChatterTextInputGate.push(text, selStart, selEnd, compStart, compEnd, owner, generation)

    /** Called from Rust (JNI, any thread): a send was accepted, the field's native copy is consumed. */
    @Suppress("unused")
    fun textInputConsume(owner: Long, generation: Long) = ChatterTextInputGate.publishReset(owner, generation)

    /** Implemented in Rust. Back hid the keyboard: drop Slint's text focus too. */
    private external fun nativeImeHiddenByBack()

    /** Route Back through the window's navigation callback, independent of Slint focus. */
    private external fun nativeBackPressed()

    override fun processMotionEvent(event: MotionEvent): Boolean {
        val requestUnbuffered = diagnosticUnbufferedTouch && event.actionMasked == MotionEvent.ACTION_DOWN &&
            event.isFromSource(android.view.InputDevice.SOURCE_TOUCHSCREEN)
        if (requestUnbuffered) {
            mSurfaceView.requestUnbufferedDispatch(event)
        }
        if (event.actionMasked == MotionEvent.ACTION_DOWN && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
            Trace.isEnabled() && (applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0) {
            Trace.setCounter("Chatter Java unbuffered issued", if (requestUnbuffered) 1L else 0L)
        }
        return super.processMotionEvent(event)
    }

    // Numeric, debuggable-only input-boundary diagnostics. Keep normal event
    // delivery unchanged; do not log positions, pointer data or content.
    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        val tracing = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && Trace.isEnabled() &&
            (applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0
        if (!tracing) return super.dispatchTouchEvent(event)
        Trace.beginSection("Chatter Java touch dispatch")
        try {
            Trace.setCounter("Chatter Java unbuffered requested", if (diagnosticUnbufferedTouch) 1L else 0L)
            Trace.setCounter("Chatter Java touch action", event.actionMasked.toLong())
            Trace.setCounter("Chatter Java touch event ms", event.eventTime)
            Trace.setCounter("Chatter Java touch age ms", SystemClock.uptimeMillis() - event.eventTime)
            return super.dispatchTouchEvent(event)
        } finally {
            Trace.endSection()
        }
    }

    // GameActivity normally forwards key events to Slint. A focused item can
    // disappear or clear focus before the next Back, leaving no FocusScope to
    // receive it. Catch the key at the Activity boundary instead. onKeyPreIme
    // consumes the press first when it belongs to the IME or selection toolbar.
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.keyCode == KeyEvent.KEYCODE_BACK) {
            if (event.action == KeyEvent.ACTION_UP && !event.isCanceled) nativeBackPressed()
            return true
        }
        // GameTextInput turns Enter in a multi-line field into an inserted "\n",
        // so the composer's key-pressed never saw Return and could not send on
        // a tablet. Hand plain Enter to Slint as the Return key: the composer
        // sends where Enter-sends is on, and a TextInput inserts the newline
        // otherwise. Shift+Enter keeps the IME's newline.
        if ((event.keyCode == KeyEvent.KEYCODE_ENTER || event.keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER) &&
            !event.isShiftPressed
        ) {
            if (event.action == KeyEvent.ACTION_DOWN) nativeImeEditorAction()
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    // With predictive Back opted out, Android may dispatch a gesture through
    // the Activity callback rather than a KEYCODE_BACK (notably on newer OSes).
    @Suppress("DEPRECATION")
    override fun onBackPressed() {
        nativeBackPressed()
    }

    /** Implemented in Rust. The IME's action key, delivered to Slint as Enter. */
    private external fun nativeImeEditorAction()

    /**
     * The soft keyboard's action key (Done — GameActivity's default
     * `IME_ACTION_DONE`) and a single-line Enter both land here, via
     * GameTextInput's `performEditorAction` / `processKeyEvent`. GameActivity
     * queues it as an editor action that android-activity surfaces as
     * `InputEvent::TextAction`, which Slint's backend drops
     * (i-slint-backend-android-activity 1.17.1 `process_inputs`): so a
     * TextInput's `accepted` never fired on a phone (New Channel's name → Description).
     * Hand it to Slint as the Enter key instead, which is what its
     * native-activity backend gets from the same key (BaseInputConnection
     * sends KEYCODE_ENTER). Not passed to super: nothing reads the queued action.
     */
    override fun onEditorAction(action: Int) {
        nativeImeEditorAction()
    }

    // The Slint helper owns this floating selection toolbar, but GameActivity's
    // surface owns pre-IME BACK. Finish the toolbar before hiding the keyboard;
    // otherwise Samsung consumes BACK without ever notifying the helper view.
    private var textSelectionMode: ActionMode? = null

    override fun onActionModeStarted(mode: ActionMode) {
        super.onActionModeStarted(mode)
        if (mode.tag == "slint-text-selection") textSelectionMode = mode
    }

    override fun onActionModeFinished(mode: ActionMode) {
        if (textSelectionMode === mode) textSelectionMode = null
        super.onActionModeFinished(mode)
    }

    // --- Back key --------------------------------------------------------------
    /**
     * Back with the soft keyboard up closes the keyboard, decided here, BEFORE
     * the key is offered to the IME.
     *
     * The IME's own Back handling is what normally does this, and on the S25
     * (Android 16, Samsung Keyboard) it did not: logcat showed the IME's
     * key-down step (`handleBack: mShowInputRequested=true, doIt=false`) —
     * which CONSUMES the press — and nothing after it, so the keyboard stayed
     * up and the app never saw Back either. The show flags are not the cause:
     * the whole path already asks for an implicit show
     * (androidwindowadapter.rs `show_soft_input(true)` → android-activity
     * `ShowImeFlags_SHOW_IMPLICIT` → GameTextInput `setSoftKeyboardActive` →
     * `imm.showSoftInput(view, SHOW_IMPLICIT)`), and `mShowInputRequested` is
     * true for any shown keyboard.
     *
     * `onKeyPreIme` on the focused view runs before the IME stage (the
     * pattern SearchView and AutoCompleteTextView use for the same job), so
     * this no longer depends on the IME finishing its half. Both halves are
     * consumed so Rust's `back-scope` (ui/app.slint) does not also pop a
     * layer: the first Back hides the keyboard, the next one navigates — what
     * the S9 already did. With no keyboard up, Back is untouched.
     */
    override fun createSurfaceView(): InputEnabledSurfaceView =
        BackHidesImeSurfaceView().also {
            slintSurface = it
            launchCover = it
        }

    // --- Refresh rate ----------------------------------------------------------
    // An app that does not vote is left at the panel's default rate, which on a
    // 120 Hz LTPO phone is often 60 Hz, so a fling never reaches the rate the
    // hardware offers. A vote held all the time would keep the panel at its top
    // rate over an idle chat, so the Slint surface votes only while the UI
    // moves: Rust (run_event_loop in the vendored android backend) calls
    // setUiMoving(true) when an animation, fling or touch drag starts and
    // setUiMoving(false) once the UI has been at rest for a moment.

    /** Fastest rate the panel offers at its current resolution; 0 below API 30. */
    @Volatile private var panelRefreshRate = 0f

    /** UI thread only. */
    private var uiMoving = false
    private var frameRateSurface: Surface? = null

    override fun surfaceCreated(holder: SurfaceHolder) {
        super.surfaceCreated(holder)
        trackFrameRateSurface(holder.surface)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        super.surfaceChanged(holder, format, width, height)
        // Rotation, a fold or a resolution change can change the modes on offer.
        trackFrameRateSurface(holder.surface)
    }

    private fun trackFrameRateSurface(surface: Surface) {
        frameRateSurface = surface
        panelRefreshRate = fastestRefreshRate()
        applyFrameRate()
    }

    /**
     * Called from Rust (JNI) on each transition between moving and at rest, never
     * per frame. Returns the panel's top rate (0 if unknown) so Rust can floor
     * its frame loop at half a vsync.
     */
    @Suppress("unused")
    fun setUiMoving(moving: Boolean): Float {
        runOnUiThread {
            uiMoving = moving
            applyFrameRate()
        }
        return panelRefreshRate
    }

    /** Highest refresh rate at the display's current resolution; 0 below API 30. */
    private fun fastestRefreshRate(): Float {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return 0f
        val display = display ?: return 0f
        val current = display.mode
        return display.supportedModes
            .filter { it.physicalWidth == current.physicalWidth && it.physicalHeight == current.physicalHeight }
            .maxOfOrNull { it.refreshRate } ?: 0f
    }

    /**
     * Vote the panel's top rate while moving; clear the vote at rest so an LTPO
     * panel can drop back down. API 36 asks UI (scrolling, flings) to vote
     * FRAME_RATE_COMPATIBILITY_AT_LEAST; DEFAULT is the game compatibility,
     * which is all API 30-35 offers.
     */
    private fun applyFrameRate() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return
        val surface = frameRateSurface?.takeIf { it.isValid } ?: return
        val rate = if (uiMoving) panelRefreshRate else 0f
        val compatibility = if (rate > 0f && Build.VERSION.SDK_INT >= API_36) {
            FRAME_RATE_COMPATIBILITY_AT_LEAST
        } else {
            Surface.FRAME_RATE_COMPATIBILITY_DEFAULT
        }
        surface.setFrameRate(rate, compatibility)
    }

    // GatedSurfaceView puts the producer gate (ChatterTextInputGate) in as the
    // view's InputConnection while the view is constructed, before GameActivity
    // registers it with native code: an accepted send consumes the IME's copy
    // of the composer in order with the keyboard's own operations.
    private inner class BackHidesImeSurfaceView : ChatterTextInputGate.GatedSurfaceView(this@MainActivity) {
        /** The current Back press started while the keyboard was up. */
        private var backHidesIme = false
        /** A hide is in flight; visible insets can lag behind that request. */
        private var imeHidePending = false
        private var backSelectionMode: ActionMode? = null

        override fun onCreateInputConnection(outAttrs: EditorInfo): com.google.androidgamesdk.gametextinput.InputConnection? {
            val connection = super.onCreateInputConnection(outAttrs) ?: return null
            imeHidePending = false
            // Message drafts, names, passwords and recovery material must not
            // enter a keyboard's personalized dictionary.
            outAttrs.imeOptions = outAttrs.imeOptions or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            // GameTextInput 4.4 setState changes the Editable then restarts input,
            // but does not refresh EditorInfo's initial selection. An IME can
            // then restore stale offsets after toolbar Select all (RC27 D2).
            // Read the actual UTF-16 spans whenever Android opens the connection.
            val editable = connection.editable
            outAttrs.initialSelStart = Selection.getSelectionStart(editable)
            outAttrs.initialSelEnd = Selection.getSelectionEnd(editable)
            return connection
        }

        override fun onKeyPreIme(keyCode: Int, event: KeyEvent): Boolean {
            if (keyCode != KeyEvent.KEYCODE_BACK) return super.onKeyPreIme(keyCode, event)
            when (event.action) {
                KeyEvent.ACTION_DOWN -> {
                    if (event.repeatCount == 0) {
                        backSelectionMode = textSelectionMode
                        val imeInsets = ViewCompat.getRootWindowInsets(this)
                        backHidesIme = backSelectionMode == null && !imeHidePending && (imeInsets
                            ?.isVisible(WindowInsetsCompat.Type.ime()) == true ||
                            (imeInsets?.getInsets(WindowInsetsCompat.Type.ime())?.bottom ?: 0) > 0)
                    }
                    if (backSelectionMode != null || backHidesIme) return true
                }
                KeyEvent.ACTION_UP -> if (backSelectionMode != null) {
                    val mode = backSelectionMode
                    backSelectionMode = null
                    if (!event.isCanceled) mode?.finish()
                    return true
                } else if (backHidesIme) {
                    backHidesIme = false
                    if (!event.isCanceled) {
                        WindowCompat.getInsetsController(window, this)
                            .hide(WindowInsetsCompat.Type.ime())
                        imeHidePending = true
                        // Slint never hears about that hide: its TextInput keeps
                        // focus and the keyboard can come straight back.
                        nativeImeHiddenByBack()
                    }
                    return true
                }
            }
            return super.onKeyPreIme(keyCode, event)
        }
    }

    /**
     * Called from Rust (JNI) when Back is pressed with nothing left to pop.
     *
     * `moveTaskToBack`, not `finish()`: the user is leaving the app, not ending
     * their session. Finishing would tear down the Activity and the native
     * process state behind it (open streams, decrypted session), so returning
     * would be a cold start. Must run on the UI thread — the Back press arrives
     * on Rust's native android_main thread.
     */
    @Suppress("unused")
    fun moveAppToBack() {
        runOnUiThread { moveTaskToBack(true) }
    }

    // --- File picker (Storage Access Framework) --------------------------------
    // Registered at construction (before onStart), per the ComponentActivity
    // contract that GameActivity inherits through AppCompatActivity.
    private val pickerCopies = java.util.concurrent.Executors.newSingleThreadExecutor { task ->
        Thread(task, "attachment-picker-copy").apply { isDaemon = true }
    }
    private val filePickerRequest = java.util.concurrent.atomic.AtomicLong(0)
    @Volatile private var pickerDestroyed = false
    private val openDocuments =
        registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
            deliverPickedUris(uris)
        }

    // Android Photo Picker (androidx): images + videos, multi-select, needs NO
    // storage permission. On devices without the system picker androidx falls
    // back to the document picker automatically. Results go through the same
    // request-tagged nativeOnFilesPicked path as SAF.
    private val pickVisualMedia =
        registerForActivityResult(ActivityResultContracts.PickMultipleVisualMedia()) { uris ->
            deliverPickedUris(uris)
        }

    // In-app camera capture. The system camera writes into an app-private temp
    // file we expose per-URI through the existing FileProvider; CAMERA is
    // requested at use. TakePicture/CaptureVideo only return success, so the
    // output file is the result. The grant flags are added because the base
    // contracts do not set them and some camera apps need write access.
    @Volatile private var pendingCaptureFile: File? = null
    private var pendingCaptureVideo = false
    private val takePhoto =
        registerForActivityResult(object : ActivityResultContracts.TakePicture() {
            override fun createIntent(context: android.content.Context, input: Uri): Intent =
                super.createIntent(context, input)
                    .addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }) { ok -> deliverCapture(ok) }
    private val captureVideo =
        registerForActivityResult(object : ActivityResultContracts.CaptureVideo() {
            override fun createIntent(context: android.content.Context, input: Uri): Intent =
                super.createIntent(context, input)
                    .addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }) { ok -> deliverCapture(ok) }
    private val cameraCapturePermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            if (granted) {
                launchPendingCapture()
            } else {
                clearPendingCapture()
                failPendingPick()
                Toast.makeText(this, "Camera permission is needed to capture", Toast.LENGTH_SHORT).show()
            }
        }

    @Volatile private var backupDestination: Uri? = null
    private val createBackupDocument =
        registerForActivityResult(ActivityResultContracts.CreateDocument("application/octet-stream")) { uri ->
            backupDestination = uri
            nativeOnBackupDestination(uri != null)
        }
    private val openBackupDocument =
        registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
            if (uri == null) nativeOnBackupDocument("")
            else pickerCopies.execute {
                val path = if (pickerDestroyed) "" else copyBackupToCache(uri)
                // onDestroy already answered the waiter; a later one is not ours.
                val delivered = synchronized(filePickerRequest) {
                    if (!pickerDestroyed) nativeOnBackupDocument(path)
                    !pickerDestroyed
                }
                if (!delivered && path.isNotEmpty()) File(path).delete()
            }
        }

    @Suppress("unused")
    fun launchBackupCreate() {
        runOnUiThread {
            try {
                check(!isFinishing && !isDestroyed)
                createBackupDocument.launch("chatter-backup.chbk")
            } catch (_: Exception) {
                Log.e(TAG, "Backup destination chooser unavailable")
                nativeOnBackupDestination(false)
            }
        }
    }

    @Suppress("unused")
    fun launchBackupOpen() {
        runOnUiThread {
            try {
                check(!isFinishing && !isDestroyed)
                openBackupDocument.launch(arrayOf("*/*"))
            } catch (_: Exception) {
                Log.e(TAG, "Backup document chooser unavailable")
                nativeOnBackupDocument("")
            }
        }
    }

    @Suppress("unused")
    fun writeBackupDocument(path: String): Boolean {
        val uri = backupDestination ?: return false
        backupDestination = null
        return try {
            val output = contentResolver.openOutputStream(uri, "wt") ?: return false
            File(path).inputStream().use { input -> output.use { input.copyTo(it) } }
            true
        } catch (_: Exception) {
            Log.e(TAG, "Backup document write failed")
            false
        }
    }

    private fun copyBackupToCache(uri: Uri): String {
        var file: File? = null
        return try {
            val staged = File.createTempFile("message_backup_", ".chbk", cacheDir)
            file = staged
            val input = contentResolver.openInputStream(uri) ?: throw java.io.IOException("No input")
            input.use { source -> staged.outputStream().use { copyBounded(source, it, BACKUP_MAX_BYTES) } }
            staged.absolutePath
        } catch (_: Exception) {
            file?.delete()
            Log.e(TAG, "Backup document read failed")
            ""
        }
    }

    private external fun nativeOnBackupDestination(selected: Boolean)
    private external fun nativeOnBackupDocument(path: String)

    /** Called from Rust (JNI) to open the document chooser. */
    @Suppress("unused")
    fun launchFilePicker(mimeTypes: Array<String>, request: Long) {
        val types = if (mimeTypes.isEmpty()) arrayOf("*/*") else mimeTypes
        runOnUiThread {
            if (pickerDestroyed || !filePickerRequest.compareAndSet(0, request)) {
                nativeOnFilesPicked(request, emptyArray())
            } else {
                try {
                    openDocuments.launch(types)
                } catch (_: Exception) {
                    filePickerRequest.compareAndSet(request, 0)
                    nativeOnFilesPicked(request, emptyArray())
                }
            }
        }
    }

    /**
     * Called from Rust (JNI) to open the Telegram-style attachment source
     * chooser. Each source (gallery photo picker, document picker, in-app
     * camera photo/video) resolves back through [nativeOnFilesPicked], so Rust
     * stages whatever is returned exactly as it does a plain file pick. Cancel —
     * of the chooser or of the chosen source — delivers an empty array so the
     * waiting Rust future completes.
     */
    @Suppress("unused")
    // The source was already chosen in the app's own themed sheet
    // (ui/chat/attach_sheet.slint), so this launches it directly — no Android
    // dialog. source: 0 gallery (photo/video), 1 file (SAF), 2 camera photo,
    // 3 camera video. Results arrive through the same deliver* callbacks, which
    // release the request slot acquired here.
    fun launchAttachmentSource(request: Long, source: Int) {
        runOnUiThread {
            if (pickerDestroyed || !filePickerRequest.compareAndSet(0, request)) {
                nativeOnFilesPicked(request, emptyArray())
                return@runOnUiThread
            }
            try {
                when (source) {
                    0 -> pickVisualMedia.launch(
                        androidx.activity.result.PickVisualMediaRequest(
                            ActivityResultContracts.PickVisualMedia.ImageAndVideo))
                    1 -> openDocuments.launch(arrayOf("*/*"))
                    2 -> beginCapture(video = false)
                    else -> beginCapture(video = true)
                }
            } catch (_: Exception) {
                Log.e(TAG, "Attachment source launch failed")
                failPendingPick()
            }
        }
    }

    /** Release the in-flight request and tell Rust nothing was picked. */
    private fun failPendingPick() {
        val request = filePickerRequest.getAndSet(0)
        if (request != 0L) nativeOnFilesPicked(request, emptyArray())
    }

    /**
     * Copy picked content:// URIs (SAF or Photo Picker) into the cache dir and
     * hand the resulting filesystem paths to Rust, threading the in-flight
     * request id so a replaced/cancelled pick can't deliver to the wrong one.
     * Mirrors the SAF OpenMultipleDocuments handler.
     */
    private fun deliverPickedUris(uris: List<Uri>) {
        val request = filePickerRequest.get()
        if (request == 0L || pickerDestroyed) return
        // Preserve selection order and one-copy-at-a-time IO off the main loop.
        pickerCopies.execute {
            val paths = uris.mapNotNull { uri ->
                if (pickerDestroyed || filePickerRequest.get() != request) null else copyToCache(uri)
            }
            val delivered = synchronized(filePickerRequest) {
                if (pickerDestroyed || filePickerRequest.get() != request) false else {
                    filePickerRequest.set(0)
                    nativeOnFilesPicked(request, paths.toTypedArray())
                }
            }
            if (!delivered) {
                // Receiver cancelled/replaced or Activity was destroyed.
                paths.forEach { path ->
                    val file = File(path)
                    file.delete()
                    file.parentFile?.delete()
                }
            } else if (paths.size < uris.size) {
                val failed = uris.size - paths.size
                runOnUiThread {
                    if (!pickerDestroyed) Toast.makeText(
                        this,
                        if (failed == 1) "Couldn't read that file" else "Couldn't read $failed files",
                        Toast.LENGTH_SHORT,
                    ).show()
                }
            }
        }
    }

    private fun beginCapture(video: Boolean) {
        pendingCaptureVideo = video
        if (ContextCompat.checkSelfPermission(this, android.Manifest.permission.CAMERA)
            == PackageManager.PERMISSION_GRANTED) {
            launchPendingCapture()
        } else {
            cameraCapturePermission.launch(android.Manifest.permission.CAMERA)
        }
    }

    private fun launchPendingCapture() {
        try {
            // Lay the capture file out exactly like copyToCache (a per-selection
            // dir under cacheDir/picked), so Rust's staging and its cleanup
            // (remove file + parent dir) apply unchanged whether the bytes came
            // from SAF, the Photo Picker or the camera.
            val dir = File(cacheDir, "picked").apply { mkdirs() }
            val selectionDir = Files.createTempDirectory(dir.toPath(), "capture_").toFile()
            val name = (if (pendingCaptureVideo) "video_" else "photo_") +
                System.currentTimeMillis() + (if (pendingCaptureVideo) ".mp4" else ".jpg")
            val file = File(selectionDir, name)
            file.createNewFile()
            pendingCaptureFile = file
            val uri = androidx.core.content.FileProvider.getUriForFile(
                this, "$packageName.viewer-media", file)
            if (pendingCaptureVideo) captureVideo.launch(uri) else takePhoto.launch(uri)
        } catch (_: Exception) {
            Log.e(TAG, "Camera capture launch failed")
            clearPendingCapture()
            failPendingPick()
        }
    }

    private fun deliverCapture(success: Boolean) {
        val file = pendingCaptureFile
        pendingCaptureFile = null
        val request = filePickerRequest.get()
        if (request == 0L || pickerDestroyed) {
            file?.let { it.delete(); it.parentFile?.delete() }
            return
        }
        val paths = if (success && file != null && file.exists() && file.length() > 0L) {
            arrayOf(file.absolutePath)
        } else {
            file?.let { it.delete(); it.parentFile?.delete() }
            emptyArray()
        }
        val delivered = synchronized(filePickerRequest) {
            if (pickerDestroyed || filePickerRequest.get() != request) false else {
                filePickerRequest.set(0)
                nativeOnFilesPicked(request, paths)
            }
        }
        if (!delivered && paths.isNotEmpty()) {
            val f = File(paths[0])
            f.delete()
            f.parentFile?.delete()
        }
    }

    private fun clearPendingCapture() {
        pendingCaptureFile?.let { it.delete(); it.parentFile?.delete() }
        pendingCaptureFile = null
    }

    /** Copy at most [max] bytes; a longer (or endless) stream fails rather than being cut. */
    private fun copyBounded(input: java.io.InputStream, out: java.io.OutputStream, max: Long) {
        val buffer = ByteArray(64 * 1024)
        var total = 0L
        while (true) {
            val n = input.read(buffer)
            if (n < 0) return
            if (pickerDestroyed) throw java.io.IOException("cancelled")
            total += n
            if (total > max) throw java.io.IOException("too large")
            out.write(buffer, 0, n)
        }
    }

    private fun copyToCache(uri: Uri, maxBytes: Long = Long.MAX_VALUE): String? {
        var copiedFile: File? = null
        return try {
            // The display name comes from another app's content provider, so it
            // is untrusted input on a path: "../../x" would resolve out of the
            // cache dir, and one over 255 bytes cannot be created. Fall back
            // when what is left cannot name a file.
            val name = queryDisplayName(uri)
                ?.let { safeFileName(it) }
                ?: "attachment_${System.nanoTime()}"
            val input = contentResolver.openInputStream(uri) ?: return null
            input.use { stream ->
                val dir = File(cacheDir, "picked").apply { mkdirs() }
                // Display names are not identities: two providers (or two
                // successive picks) can both return "image.jpg". Keep the
                // name for the attachment UI, but never overwrite a pending
                // attachment's bytes with a later selection.
                val selectionDir = Files.createTempDirectory(dir.toPath(), "selection_").toFile()
                val out = File(selectionDir, name)
                copiedFile = out
                out.outputStream().use { copyBounded(stream, it, maxBytes) }
                out.absolutePath
            }
        } catch (_: Exception) {
            copiedFile?.delete()
            copiedFile?.parentFile?.delete()
            // Provider URIs and exception messages can identify private files.
            Log.e(TAG, "Attachment copy failed")
            null
        }
    }

    /** Null when the provider throws, has no such column, or left it empty: the bytes may still be readable. */
    private fun queryDisplayName(uri: Uri): String? = runCatching {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            val index = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
            if (index >= 0 && c.moveToFirst() && !c.isNull(index)) c.getString(index) else null
        }
    }.getOrNull()

    /** Implemented in Rust (libchatter_ui.so). Delivers picked file paths. */
    private external fun nativeOnFilesPicked(request: Long, paths: Array<String>): Boolean

    private data class FullScreenCallPrompt(val message: String, val allow: String, val later: String)

    private var fullScreenCallPrompt: FullScreenCallPrompt? = null
    private var fullScreenCallDialog: android.app.AlertDialog? = null
    private val runtimePermissionRequests = RuntimePermissionQueue()

    private fun refreshFullScreenCallState(): Int {
        if (Build.VERSION.SDK_INT < 34) return 0
        val allowed = getSystemService(NotificationManager::class.java)?.canUseFullScreenIntent() == true
        val state = if (allowed) 2 else 1
        nativeFullScreenCallState(state)
        return state
    }

    @androidx.annotation.Keep
    fun prepareFullScreenCallPrompt(message: String, allow: String, later: String) {
        if (Build.VERSION.SDK_INT < 34) return
        runOnUiThread {
            fullScreenCallPrompt = FullScreenCallPrompt(message, allow, later)
            refreshFullScreenCallState()
            maybeShowFullScreenCallPrompt()
        }
    }

    private fun maybeShowFullScreenCallPrompt() {
        val prompt = fullScreenCallPrompt ?: return
        if (!activityResumed || !window.decorView.hasWindowFocus() || runtimePermissionRequests.hasRequests() ||
            isFinishing || isDestroyed || lockScreenCallId != null || unifiedPushDialog != null ||
            getSystemService(KeyguardManager::class.java)?.isKeyguardLocked == true) return

        val prefs = getPreferences(MODE_PRIVATE)
        if (prefs.getBoolean("full_screen_call_prompt_shown", false)) {
            fullScreenCallPrompt = null
            return
        }
        if (getSystemService(NotificationManager::class.java)?.areNotificationsEnabled() != true ||
            refreshFullScreenCallState() != 1) return

        val dialog = android.app.AlertDialog.Builder(this)
            .setMessage(prompt.message)
            .setNegativeButton(prompt.later, null)
            .setPositiveButton(prompt.allow) { _, _ -> openFullScreenCallSettings() }
            .create()
        dialog.setOnDismissListener {
            fullScreenCallDialog = null
            updateAppVisibility(window.decorView.hasWindowFocus())
        }
        fullScreenCallPrompt = null
        fullScreenCallDialog = dialog
        dialog.show()
        prefs.edit().putBoolean("full_screen_call_prompt_shown", true).apply()
    }

    @androidx.annotation.Keep
    fun openFullScreenCallSettings() {
        if (Build.VERSION.SDK_INT < 34) return
        runOnUiThread {
            try {
                startActivity(Intent(
                    Settings.ACTION_MANAGE_APP_USE_FULL_SCREEN_INTENT,
                    Uri.fromParts("package", packageName, null)
                ))
            } catch (_: ActivityNotFoundException) {
                try {
                    startActivity(Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                        .putExtra(Settings.EXTRA_APP_PACKAGE, packageName))
                } catch (_: ActivityNotFoundException) {
                    Log.w("ChatterCalls", "App notification settings unavailable")
                }
            }
        }
    }

    private external fun nativeFullScreenCallState(state: Int)

    // --- UnifiedPush consent -----------------------------------------------------
    // An installed distributor (e.g. ntfy) is only used once the user picks it
    // here: it would see when every wake arrives. Declining keeps Chatter's own
    // socket and is remembered per distributor; a newly installed one is offered.
    // Core hands the prompt over on every App Lock refresh, with `unlocked`
    // false while App Lock covers the app, so it never shows over the lock.
    private data class UnifiedPushPrompt(val title: String, val decline: String)
    private var unifiedPushPrompt: UnifiedPushPrompt? = null
    private var unifiedPushDialog: android.app.AlertDialog? = null

    @androidx.annotation.Keep
    fun prepareUnifiedPushPrompt(title: String, decline: String, unlocked: Boolean) {
        runOnUiThread {
            // Core is up (it called us), so a pending reset or endpoint can run.
            UnifiedPushReceiver.flushPending(this)
            if (!unlocked) {
                unifiedPushPrompt = null
                unifiedPushDialog?.dismiss()
                return@runOnUiThread
            }
            unifiedPushPrompt = UnifiedPushPrompt(title, decline)
            maybeShowUnifiedPushPrompt()
        }
    }

    private fun maybeShowUnifiedPushPrompt() {
        val prompt = unifiedPushPrompt ?: return
        if (!messagingSignedIn || !activityResumed || !window.decorView.hasWindowFocus() ||
            runtimePermissionRequests.hasRequests() || fullScreenCallDialog != null ||
            unifiedPushDialog != null || isFinishing || isDestroyed || lockScreenCallId != null) return
        val offered = UnifiedPushReceiver.distributorsToOffer(this)
        if (offered.isEmpty()) return
        // Label plus package name: an app can call itself "ntfy", it cannot
        // take ntfy's package name.
        val labels = offered.map { pkg ->
            val label = try {
                packageManager.getApplicationLabel(packageManager.getApplicationInfo(pkg, 0)).toString()
            } catch (_: Exception) {
                null
            }
            if (label == null || label == pkg) pkg else "$label\n$pkg"
        }.toTypedArray()
        // Not cancelable: only an explicit pick or decline is an answer, so a
        // stray tap outside neither enrols nor silences the question.
        val dialog = android.app.AlertDialog.Builder(this)
            .setTitle(prompt.title)
            .setItems(labels) { _, which -> UnifiedPushReceiver.choose(this, offered[which]) }
            .setNegativeButton(prompt.decline) { _, _ -> UnifiedPushReceiver.decline(this, offered) }
            .setCancelable(false)
            .create()
        dialog.setOnDismissListener {
            unifiedPushDialog = null
            updateAppVisibility(window.decorView.hasWindowFocus())
        }
        unifiedPushDialog = dialog
        dialog.show()
    }

    // --- Runtime permissions ---------------------------------------------------
    private val permissionRequest =
        registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { result ->
            val requestId = runtimePermissionRequests.completeActive()?.id ?: 0L
            val granted = result.filterValues { it }.keys.toTypedArray()
            val denied = result.filterValues { !it }.keys.toTypedArray()
            callAudio.retryMediaService()
            nativeOnPermissionsResult(requestId, granted, denied)
            window.decorView.post { launchNextRuntimePermissionRequest() }
        }

    private fun launchNextRuntimePermissionRequest() {
        while (true) {
            val request = runtimePermissionRequests.startNext() ?: break
            try {
                permissionRequest.launch(request.permissions)
                return
            } catch (error: RuntimeException) {
                runtimePermissionRequests.completeActive()
                Log.w("ChatterCalls", "Runtime permission request unavailable", error)
                nativeOnPermissionsResult(request.id, emptyArray(), emptyArray())
            }
        }
        if (Build.VERSION.SDK_INT >= 34) maybeShowFullScreenCallPrompt()
    }

    /** Android 11 and older require system Location for BLE discovery. */
    @Suppress("unused")
    fun meshLocationEnabled(): Boolean {
        if (android.os.Build.VERSION.SDK_INT >= 31) return true
        val manager = getSystemService(android.content.Context.LOCATION_SERVICE) as? android.location.LocationManager
            ?: return false
        return if (android.os.Build.VERSION.SDK_INT >= 28) manager.isLocationEnabled
        else manager.isProviderEnabled(android.location.LocationManager.GPS_PROVIDER) ||
            manager.isProviderEnabled(android.location.LocationManager.NETWORK_PROVIDER)
    }

    /** Called from Rust (JNI). True if [permission] is already granted. */
    @Suppress("unused")
    fun hasPermission(permission: String): Boolean =
        ContextCompat.checkSelfPermission(this, permission) == PackageManager.PERMISSION_GRANTED

    /** Called from Rust (JNI). Shows the system grant dialog for [permissions]. */
    @Suppress("unused")
    fun requestPermissions(permissions: Array<String>, requestId: Long) {
        runOnUiThread {
            if (isFinishing || isDestroyed) {
                nativeOnPermissionsResult(requestId, emptyArray(), emptyArray())
                return@runOnUiThread
            }
            runtimePermissionRequests.enqueue(requestId, permissions)
            launchNextRuntimePermissionRequest()
        }
    }

    /** Explain a refused call permission ([permission] is its display name) with a path to app settings. */
    @Suppress("unused")
    fun showCallPermissionDenied(permission: String) {
        runOnUiThread {
            // Rust passes the user-facing name ("Microphone", "Camera").
            android.app.AlertDialog.Builder(this)
                .setMessage("$permission permission is needed for calls.")
                .setNegativeButton("Close", null)
                .setPositiveButton("Open app settings") { _, _ ->
                    startActivity(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                        Uri.parse("package:$packageName")))
                }
                .show()
        }
    }

    /** Implemented in Rust (libchatter_ui.so). Delivers grant results. */
    private external fun nativeOnPermissionsResult(requestId: Long, granted: Array<String>, denied: Array<String>)

    /** Called from Rust (JNI, platform/android/qr_scanner.rs). See QrScanner. */
    @Suppress("unused")
    fun scanQrCode() {
        runOnUiThread {
            activeQrScanner?.replace()
            if (isFinishing || isDestroyed) {
                QrScanner.nativeOnQrScanned(null)
                return@runOnUiThread
            }
            val scanner = QrScanner(this)
            activeQrScanner = scanner
            try {
                scanner.show()
            } catch (error: Exception) {
                Log.e(TAG, "QR scanner could not open", error)
                scanner.cancel()
            }
        }
    }

    private var activeQrScanner: QrScanner? = null

    /** The scanner finished; UI thread only. */
    internal fun scannerClosed(scanner: QrScanner) {
        if (activeQrScanner === scanner) activeQrScanner = null
    }

    // --- Camera capture (CameraX → I420/NV12 → Rust/LiveKit) -------------------
    private var cameraProvider: ProcessCameraProvider? = null
    private var cameraAnalysis: ImageAnalysis? = null
    private var cameraRequestGeneration = 0
    private val cameraExecutor = Executors.newSingleThreadExecutor()
    private var cameraFrameBytes = ByteArray(0)

    /** Called from Rust (JNI) when a call starts publishing video. */
    @Suppress("unused", "UNUSED_PARAMETER")
    fun startCamera(width: Int, height: Int, fps: Int, front: Boolean) {
        runOnUiThread {
            if (isDestroyed || cameraExecutor.isShutdown) return@runOnUiThread
            val requestGeneration = ++cameraRequestGeneration
            val future = ProcessCameraProvider.getInstance(this)
            future.addListener({
                if (isDestroyed || cameraExecutor.isShutdown ||
                    requestGeneration != cameraRequestGeneration) return@addListener
                val provider = try {
                    future.get()
                } catch (e: Exception) {
                    Log.e(TAG, "CameraProvider unavailable", e)
                    return@addListener
                }
                cameraProvider = provider
                val analysis = ImageAnalysis.Builder()
                    .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                    .setOutputImageFormat(ImageAnalysis.OUTPUT_IMAGE_FORMAT_YUV_420_888)
                    .build()
                cameraAnalysis = analysis
                analysis.setAnalyzer(cameraExecutor) { image ->
                    try {
                        val uPlane = image.planes[1]
                        val vPlane = image.planes[2]
                        val chromaRows = image.height / 2
                        val lastUvRow = (chromaRows - 1) * uPlane.rowStride
                        val format = if (uPlane.pixelStride == 2 && vPlane.pixelStride == 2 &&
                            image.width >= 4 &&
                            uPlane.rowStride == vPlane.rowStride &&
                            uPlane.rowStride >= image.width &&
                            uPlane.buffer.limit() >= lastUvRow + image.width - 1 &&
                            vPlane.buffer.limit() >= lastUvRow + image.width - 1 &&
                            nativeChromaIsNv12(uPlane.buffer, vPlane.buffer)) 1 else 0
                        val frame = yuv420ToI420(image, format)
                        nativeOnCameraFrame(
                            frame,
                            image.width,
                            image.height,
                            image.imageInfo.rotationDegrees,
                            image.imageInfo.timestamp / 1000, // ns → µs
                            format,
                        )
                    } catch (e: Exception) {
                        Log.e(TAG, "frame convert failed", e)
                    } finally {
                        image.close()
                    }
                }
                val selector = if (front) {
                    CameraSelector.DEFAULT_FRONT_CAMERA
                } else {
                    CameraSelector.DEFAULT_BACK_CAMERA
                }
                try {
                    CallMediaService.withCamera(this) { owner ->
                        if (owner == null || isDestroyed || requestGeneration != cameraRequestGeneration) {
                            analysis.clearAnalyzer()
                            if (cameraAnalysis === analysis) cameraAnalysis = null
                            if (owner == null) Log.w(TAG, "Call camera service unavailable")
                            return@withCamera
                        }
                        try {
                            provider.unbindAll()
                            provider.bindToLifecycle(owner, selector, analysis)
                        } catch (error: Exception) {
                            Log.e(TAG, "Call camera binding failed", error)
                            analysis.clearAnalyzer()
                        }
                    }
                } catch (e: Exception) {
                    Log.e(TAG, "bindToLifecycle failed", e)
                }
            }, ContextCompat.getMainExecutor(this))
        }
    }

    /** Called from Rust (JNI) when video capture stops. */
    @Suppress("unused")
    fun stopCamera() {
        runOnUiThread {
            cameraRequestGeneration++
            cameraAnalysis?.let { analysis ->
                analysis.clearAnalyzer()
                cameraProvider?.unbind(analysis)
            }
            cameraAnalysis = null
        }
    }

    /** Pack CameraX planes as I420 or NV12 into the analyzer's reusable array. */
    private fun yuv420ToI420(image: ImageProxy, format: Int): ByteArray {
        val w = image.width
        val h = image.height
        val ySize = w * h
        val cSize = (w / 2) * (h / 2)
        val size = ySize + 2 * cSize
        if (cameraFrameBytes.size != size) cameraFrameBytes = ByteArray(size)
        val out = cameraFrameBytes
        copyPlane(image.planes[0], w, h, out, 0)
        if (format == 1) {
            val u = image.planes[1].buffer
            val v = image.planes[2].buffer
            val rowStride = image.planes[1].rowStride
            for (r in 0 until h / 2) {
                val rowStart = r * rowStride
                val available = minOf(w, u.limit() - rowStart)
                u.position(rowStart)
                u.get(out, ySize + r * w, available)
                // Android's overlapping U/V views often omit the last V byte.
                if (available < w) {
                    v.position(rowStart + available - 1)
                    out[ySize + r * w + available] = v.get()
                }
            }
        } else {
            copyPlane(image.planes[1], w / 2, h / 2, out, ySize)
            copyPlane(image.planes[2], w / 2, h / 2, out, ySize + cSize)
        }
        return out
    }

    private fun copyPlane(plane: ImageProxy.PlaneProxy, width: Int, height: Int, out: ByteArray, offset: Int) {
        val buffer = plane.buffer
        val rowStride = plane.rowStride
        val pixelStride = plane.pixelStride
        var outPos = offset
        if (pixelStride == 1) {
            for (r in 0 until height) {
                buffer.position(r * rowStride)
                buffer.get(out, outPos, width)
                outPos += width
            }
        } else {
            // Unusual planar layout with gaps; the common semi-planar case uses NV12 above.
            val rowBuf = ByteArray(width * pixelStride)
            for (r in 0 until height) {
                buffer.position(r * rowStride)
                val toRead = minOf(rowBuf.size, buffer.remaining())
                buffer.get(rowBuf, 0, toRead)
                var i = 0
                var c = 0
                while (c < width) {
                    out[outPos++] = rowBuf[i]
                    i += pixelStride
                    c++
                }
            }
        }
    }

    /**
     * Implemented in Rust (call_actions.rs). True only if V starts one byte
     * after U in memory. Pixel values cannot tell NV12 from NV21: grey or flat
     * chroma matches both, and a wrong guess swaps red and blue.
     */
    private external fun nativeChromaIsNv12(u: java.nio.ByteBuffer, v: java.nio.ByteBuffer): Boolean

    /** Implemented in Rust (libchatter_ui.so). Format 0=I420, 1=NV12. */
    private external fun nativeOnCameraFrame(
        i420: ByteArray,
        width: Int,
        height: Int,
        rotation: Int,
        timestampUs: Long,
        format: Int,
    )

    private companion object {
        // Account/process state survives Activity recreation.
        @Volatile private var messagingSignedIn = false
        private var messagingBackground = false
        private var leftoversSwept = false
        const val TAG = "ChatterFilePicker"
        const val THEME_PREFS = "chatter_theme"
        const val THEME_MODE = "mode"
        const val LAUNCH_COVER_TIMEOUT_MS = 5_000L
        // Bounds on what an untrusted sender can make us copy/hold.
        const val SHARE_TEXT_MAX = 64 * 1024 // UTF-16 units
        const val SHARE_MAX_FILES = 32
        // Total bytes copied per share: core's one-attachment cap
        // (chatter-attachment-crypto MAX_ATTACHMENT_SIZE), so nothing that could
        // have been sent is refused.
        const val SHARE_MAX_BYTES = 2L * 1024 * 1024 * 1024
        const val BACKUP_MAX_BYTES = 1024L * 1024 * 1024

        // compileSdk is 35; these are Build.VERSION_CODES.BAKLAVA and
        // Surface.FRAME_RATE_COMPATIBILITY_AT_LEAST from the API 36 SDK.
        const val API_36 = 36
        const val FRAME_RATE_COMPATIBILITY_AT_LEAST = 2
    }
}

/** Picker selections and staged backups in [cacheDir]; all are plaintext or key material in transit. */
internal fun leftoverCopies(cacheDir: File): List<File> =
    File(cacheDir, "picked").listFiles().orEmpty().toList() +
        cacheDir.listFiles { file -> file.name.startsWith("message_backup_") && file.name.endsWith(".chbk") }.orEmpty()
