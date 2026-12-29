package com.chatter.client

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.view.WindowManager
import android.net.ConnectivityManager
import java.nio.ByteBuffer
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.os.SystemClock
import android.util.DisplayMetrics
import android.util.Log

/** Owns the projection and its typed foreground-service lifetime. */
class ScreenShareService : Service() {
    private external fun nativeOnScreenStarted(token: Long, width: Int, height: Int, metered: Boolean)
    /** False once Rust stopped [token] or refused its dimensions. Implemented in call_actions.rs. */
    private external fun nativeScreenShareAccepted(token: Long): Boolean
    private external fun nativeOnScreenFrame(token: Long, rgba: ByteBuffer, rowStride: Int, pixelStride: Int, width: Int, height: Int, timestampUs: Long, metered: Boolean)
    private external fun nativeOnScreenStopped(token: Long)
    private external fun nativeTargetFps(): Int

    private val frameLock = Any()
    private var token = 0L
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var reader: ImageReader? = null
    private var thread: HandlerThread? = null
    private var captureHandler: Handler? = null
    private var nextFrameNs = 0L
    private var deferredScheduled = false
    private var stopping = false
    private var targetFps = 30
    private var metered = true
    private var lastNetworkCheckNs = 0L
    private var captureWidth = 0
    private var captureHeight = 0

    private val deferredDrain = Runnable {
        synchronized(frameLock) {
            deferredScheduled = false
            if (!stopping) {
                reader?.let { drainLatestFrame(it) }
            }
        }
    }

    private fun drainLatestFrame(source: ImageReader) {
        val now = SystemClock.elapsedRealtimeNanos()
        val effectiveFps = nativeTargetFps().coerceIn(1, targetFps)
        val periodNs = 1_000_000_000L / effectiveFps
        if (now < nextFrameNs) {
            // Defer instead of acquiring and discarding: VirtualDisplay emits
            // no further callbacks once UI motion settles, so dropping the last
            // frame leaves viewers frozen on a stale mid-scroll frame.
            if (!deferredScheduled) {
                val delayMs = ((nextFrameNs - now + 999_999L) / 1_000_000L).coerceAtLeast(1L)
                if (captureHandler?.postDelayed(deferredDrain, delayMs) == true) {
                    deferredScheduled = true
                }
            }
            return
        }
        val image = try { source.acquireLatestImage() }
            catch (_: IllegalStateException) { null }
            ?: return
        try {
            // Preserve phase with half-period credit during steady motion, and
            // reset cleanly to a full period after an idle gap so bursts never
            // accumulate.
            nextFrameNs = if (nextFrameNs == 0L || now - nextFrameNs > periodNs) {
                now + periodNs
            } else {
                maxOf(nextFrameNs + periodNs, now + periodNs / 2)
            }
            val plane = image.planes[0]
            updateNetwork(now)
            // Synchronous JNI borrows the plane only until this returns.
            nativeOnScreenFrame(token, plane.buffer, plane.rowStride, plane.pixelStride,
                captureWidth, captureHeight, now / 1000, metered)
        } catch (error: Exception) {
            Log.e("ScreenShare", "Frame capture failed", error)
            stopSelf()
        } finally {
            try { image.close() } catch (_: IllegalStateException) { }
        }
    }

    private fun updateNetwork(now: Long) {
        if (lastNetworkCheckNs == 0L || now - lastNetworkCheckNs >= 2_000_000_000L) {
            metered = getSystemService(ConnectivityManager::class.java).isActiveNetworkMetered
            lastNetworkCheckNs = now
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "Screen sharing", NotificationManager.IMPORTANCE_LOW)
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val requestedToken = intent?.takeIf { it.action == START }?.getLongExtra(TOKEN, 0L) ?: 0L
        try {
            // Promote every start first, even a withdrawn one: stopping before
            // startForeground crashes the app.
            val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
            val notification = Notification.Builder(this, CHANNEL)
                .setContentTitle("Chatter is sharing your screen")
                .setSmallIcon(R.drawable.ic_stat_chatter)
                .setColor(0xFF2DD4BF.toInt())
                .setContentIntent(open).setOngoing(true).build()
            // Android 14+ rejects getMediaProjection until this promotion succeeds.
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
            } else {
                startForeground(ID, notification)
            }
        } catch (error: Exception) {
            Log.e("ScreenShare", "Foreground promotion failed", error)
            refuseStart(requestedToken, startId)
            return START_NOT_STICKY
        }
        // A second start must not stop the projection already owned by this
        // service, and a withdrawn one must never reach getMediaProjection.
        if (token != 0L || intent == null || !gate.promote(requestedToken)) {
            refuseStart(requestedToken, startId)
            return START_NOT_STICKY
        }
        token = requestedToken
        try {
            targetFps = intent.getIntExtra(FPS, 30).coerceIn(1, 30)
            updateNetwork(SystemClock.elapsedRealtimeNanos())
            val manager = getSystemService(MediaProjectionManager::class.java)
            @Suppress("DEPRECATION")
            val consent = if (Build.VERSION.SDK_INT >= 33)
                intent.getParcelableExtra(DATA, Intent::class.java)
                else intent.getParcelableExtra(DATA)
            val granted = consent ?: error("Missing projection consent")
            val projection = manager.getMediaProjection(intent.getIntExtra(RESULT, 0), granted)
                ?: error("MediaProjection unavailable")
            this.projection = projection
            val metrics = DisplayMetrics()
            getSystemService(WindowManager::class.java).defaultDisplay.getRealMetrics(metrics)
            val scale = minOf(1.0, 1920.0 / maxOf(metrics.widthPixels, metrics.heightPixels))
            // Android's H.264 encoder requires even dimensions. Keep capture
            // divisible by eight so the 1x/2x/4x adaptation ladder stays even.
            val width = ((metrics.widthPixels * scale).toInt() and -8).coerceAtLeast(8)
            val height = ((metrics.heightPixels * scale).toInt() and -8).coerceAtLeast(8)
            val worker = HandlerThread("ChatterScreenCapture").also { it.start() }
            thread = worker
            val handler = Handler(worker.looper)
            captureHandler = handler
            captureWidth = width
            captureHeight = height
            projection.registerCallback(object : MediaProjection.Callback() {
                override fun onStop() { stopSelf() }
            }, handler)
            // Three slots let SurfaceFlinger write without stalling while a
            // deferred trailing frame waits up to one frame period to drain.
            val reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 3)
            this.reader = reader
            reader.setOnImageAvailableListener({ source ->
                synchronized(frameLock) {
                    if (!stopping) drainLatestFrame(source)
                }
            }, handler)
            // Install dimensions before ImageReader can deliver its first frame.
            nativeOnScreenStarted(token, width, height, metered)
            // The share may have been stopped while consent and setup ran.
            if (!nativeScreenShareAccepted(token)) {
                stopSelf()
                return START_NOT_STICKY
            }
            display = projection.createVirtualDisplay("Chatter screen", width, height,
                metrics.densityDpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                reader.surface, null, handler)
        } catch (error: Exception) {
            Log.e("ScreenShare", "Projection start failed", error)
            stopSelf()
        }
        return START_NOT_STICKY
    }

    /** Tell the caller this start did not happen; a projection already running here continues. */
    private fun refuseStart(refused: Long, startId: Int) {
        if (refused == token && refused != 0L) return
        gate.release(refused)
        if (refused != 0L) nativeOnScreenStopped(refused)
        if (token != 0L) return
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf(startId)
    }

    override fun onDestroy() {
        if (!stopping) {
            stopping = true
            val ended = token
            token = 0L
            gate.release(ended)
            runCatching { reader?.setOnImageAvailableListener(null, null) }
            // ImageReader.close invalidates plane memory. Wait for the one
            // synchronous JNI borrower before releasing its backing storage.
            synchronized(frameLock) {
                captureHandler?.removeCallbacks(deferredDrain)
                deferredScheduled = false
                captureHandler = null
                runCatching { display?.release() }
                runCatching { reader?.close() }
                runCatching { projection?.stop() }
            }
            thread?.quitSafely()
            if (ended != 0L) nativeOnScreenStopped(ended)
        }
        super.onDestroy()
    }

    companion object {
        private const val CHANNEL = "chatter_screen_share"
        private const val ID = 0x4353
        private const val START = "com.chatter.client.START_SCREEN_SHARE"
        private const val TOKEN = "token"
        private const val RESULT = "result"
        private const val DATA = "data"
        private const val FPS = "fps"

        // Main thread only: Activity callbacks and Service lifecycle callbacks.
        private val gate = ForegroundTokenGate()

        fun start(context: Context, token: Long, resultCode: Int, data: Intent, fps: Int = 30) {
            check(!gate.busy) { "Screen share already starting or active" }
            gate.request(token)
            try {
                context.startForegroundService(Intent(context, ScreenShareService::class.java)
                    .setAction(START).putExtra(TOKEN, token).putExtra(RESULT, resultCode)
                    .putExtra(DATA, data).putExtra(FPS, fps))
            } catch (error: Exception) {
                gate.release(token)
                throw error
            }
        }

        fun stop(context: Context) {
            if (gate.cancel()) context.stopService(Intent(context, ScreenShareService::class.java))
        }
    }
}
