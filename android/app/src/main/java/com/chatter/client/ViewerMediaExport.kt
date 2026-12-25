package com.chatter.client

import android.app.DownloadManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.PersistableBundle
import android.os.SystemClock
import android.provider.MediaStore
import androidx.core.content.FileProvider
import java.io.File
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

/** Explicit exports use a detached descriptor: Rust streams authenticated ranges. */
internal object ViewerMediaExport {
    private data class Pending(val uri: Uri?, val file: File?, val mime: String, val copy: Boolean, val pdf: Boolean)
    private val pending = ConcurrentHashMap<Long, Pending>()
    private val next = AtomicLong(1)
    private const val PDF_LIFETIME_MS = 5 * 60 * 1000L
    private val cleanupHandler = Handler(Looper.getMainLooper())
    private val pdfCleanup = ConcurrentHashMap<Long, Runnable>()
    private val pdfDeadline = ConcurrentHashMap<Long, Long>()
    @Volatile private var lastLegacyDownload: Pair<Uri, String>? = null

    @Synchronized fun begin(context: Context, name: String, mime: String, copy: Boolean, pdf: Boolean = false): LongArray? {
        if (!started || !cacheReady) return null
        val safeName = safeFileName(name) ?: "media"
        if (copy && !mime.startsWith("image/")) return null
        if (pdf && (copy || mime !in setOf("application/pdf", "text/plain"))) return null
        val token = next.getAndIncrement()
        if (token <= 0) return null
        var uri: Uri? = null
        var file: File? = null
        return try {
            val descriptor: ParcelFileDescriptor
            if (!copy && !pdf && Build.VERSION.SDK_INT >= 29) {
                val values = ContentValues().apply {
                    put(MediaStore.Downloads.DISPLAY_NAME, safeName)
                    put(MediaStore.Downloads.MIME_TYPE, mime)
                    put(MediaStore.Downloads.RELATIVE_PATH, "${Environment.DIRECTORY_DOWNLOADS}/Chatter")
                    put(MediaStore.Downloads.IS_PENDING, 1)
                }
                uri = context.contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                    ?: return null
                descriptor = context.contentResolver.openFileDescriptor(uri, "w") ?: error("Output unavailable")
            } else {
                val base = if (copy || pdf) context.cacheDir
                    else context.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: return null
                val folder = File(base, if (pdf) "viewer-pdf" else if (copy) "viewer-clipboard" else "Chatter").apply { check(mkdirs() || isDirectory) }
                val clipboardExtension = if (copy) when (mime.substringBefore(';').lowercase()) {
                    "image/png" -> ".png"; "image/jpeg" -> ".jpg"; "image/webp" -> ".webp"
                    "image/gif" -> ".gif"; "image/bmp" -> ".bmp"; "image/avif" -> ".avif"
                    "image/tiff" -> ".tif"; "image/heic" -> ".heic"; "image/heif" -> ".heif"
                    else -> return null
                } else ""
                val candidate = File(folder, "${UUID.randomUUID()}-$safeName$clipboardExtension${if (pdf && mime == "application/pdf") ".pdf" else ""}")
                check(candidate.createNewFile()) // claim ownership before cleanup/truncation
                file = candidate
                descriptor = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_WRITE_ONLY or ParcelFileDescriptor.MODE_CREATE or ParcelFileDescriptor.MODE_TRUNCATE)
            }
            pending[token] = Pending(uri, file, mime, copy, pdf)
            if (pdf && file != null) {
                val exported = file ?: error("File unavailable")
                val appContext = context.applicationContext
                val cleanup = object : Runnable {
                    override fun run() {
                        synchronized(this@ViewerMediaExport) {
                            val remaining = (pdfDeadline[token] ?: return@synchronized) - SystemClock.elapsedRealtime()
                            if (remaining > 0) {
                                cleanupHandler.postDelayed(this, remaining)
                                return@synchronized
                            }
                            pdfDeadline.remove(token)
                            pdfCleanup.remove(token)
                            pending.remove(token)
                            try {
                                val grant = FileProvider.getUriForFile(appContext, "${appContext.packageName}.viewer-media", exported)
                                appContext.revokeUriPermission(grant, Intent.FLAG_GRANT_READ_URI_PERMISSION)
                            } catch (_: Exception) {}
                            exported.delete()
                        }
                    }
                }
                pdfCleanup[token] = cleanup
                pdfDeadline[token] = SystemClock.elapsedRealtime() + PDF_LIFETIME_MS
                // Also bound exports whose native writer never calls finish.
                cleanupHandler.postDelayed(cleanup, PDF_LIFETIME_MS)
            }
            descriptor.use { longArrayOf(token, it.detachFd().toLong()) }
        } catch (_: Exception) {
            pending.remove(token)
            pdfCleanup.remove(token)?.let { cleanupHandler.removeCallbacks(it) }
            pdfDeadline.remove(token)
            if (uri != null) try { context.contentResolver.delete(uri, null, null) } catch (_: Exception) {}
            file?.delete()
            null
        }
    }

    @Synchronized fun finish(context: Context, token: Long, success: Boolean): Boolean {
        val item = pending.remove(token) ?: return false
        val cleanup = pdfCleanup[token]
        if (cleanup != null) cleanupHandler.removeCallbacks(cleanup)
        fun discard() {
            pdfCleanup.remove(token)
            pdfDeadline.remove(token)
            if (item.uri != null) try { context.contentResolver.delete(item.uri, null, null) } catch (_: Exception) {}
            item.file?.delete()
        }
        if (!success) { discard(); return false }
        return try {
            if (item.pdf) {
                val uri = FileProvider.getUriForFile(context, "${context.packageName}.viewer-media", item.file ?: error("File unavailable"))
                context.startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(uri, item.mime).apply {
                    clipData = ClipData.newUri(context.contentResolver, "Chatter document", uri)
                    addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                })
            } else if (item.copy) {
                val uri = FileProvider.getUriForFile(context, "${context.packageName}.viewer-media", item.file ?: error("File unavailable"))
                val clip = ClipData.newUri(context.contentResolver, "Chatter image", uri)
                if (Build.VERSION.SDK_INT >= 33) clip.description.extras = PersistableBundle().apply {
                    putBoolean("android.content.extra.IS_SENSITIVE", true)
                }
                context.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
            } else if (item.uri != null && Build.VERSION.SDK_INT >= 29) {
                val published = ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }
                check(context.contentResolver.update(item.uri, published, null, null) == 1)
            } else {
                val uri = FileProvider.getUriForFile(context, "${context.packageName}.viewer-media", item.file ?: error("File unavailable"))
                lastLegacyDownload = uri to item.mime
            }
            // The viewer gets its full handoff window even after a slow export.
            if (item.pdf && cleanup != null) {
                pdfDeadline[token] = SystemClock.elapsedRealtime() + PDF_LIFETIME_MS
                cleanupHandler.postDelayed(cleanup, PDF_LIFETIME_MS)
            }
            true
        } catch (_: Exception) { discard(); false }
    }

    private var started = false
    private var sessionRevision: Long? = null
    private var cacheReady = false

    /** Once per process, before the native Activity starts exporting. */
    @Synchronized fun startup(context: Context) {
        if (started) return
        started = true
        cacheReady = clearPrivateExports(context)
    }

    /** Retire tokens before deleting files, so late finish cannot publish a URI. */
    @Synchronized fun sessionChanged(context: Context, revision: Long): Boolean {
        if (sessionRevision == revision) return cacheReady
        sessionRevision = revision
        cacheReady = clearPrivateExports(context)
        return cacheReady
    }

    private fun clearPrivateExports(context: Context): Boolean {
        var ok = true
        pdfCleanup.values.forEach { cleanupHandler.removeCallbacks(it) }
        pdfCleanup.clear()
        pdfDeadline.clear()
        val retired = pending.values.toList()
        pending.clear()
        retired.forEach { item ->
            if (item.uri != null) try { context.contentResolver.delete(item.uri, null, null) } catch (_: Exception) { ok = false }
            if (item.file != null && item.file.exists() && !item.file.delete()) ok = false
        }
        lastLegacyDownload = null
        // Do not erase an unrelated clipboard item. Access can be denied in
        // background; revocation and unlinking below remain authoritative.
        try {
            val clipboard = context.getSystemService(ClipboardManager::class.java)
            val clip = clipboard.primaryClip
            val ours = clip != null && (0 until clip.itemCount).any {
                val uri = clip.getItemAt(it).uri
                uri?.authority == "${context.packageName}.viewer-media" && uri.path?.startsWith("/viewer-clipboard/") == true
            }
            if (ours) {
                if (Build.VERSION.SDK_INT >= 28) clipboard.clearPrimaryClip()
                else clipboard.setPrimaryClip(ClipData.newPlainText("", ""))
            }
        } catch (_: Exception) { /* clipboard service may refuse background reads */ }
        listOf("viewer-pdf", "viewer-clipboard").forEach { name ->
            val folder = File(context.cacheDir, name)
            folder.listFiles()?.forEach { file ->
                try {
                    val uri = FileProvider.getUriForFile(context, "${context.packageName}.viewer-media", file)
                    context.revokeUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION)
                } catch (_: Exception) { ok = false }
                if (file.exists() && !file.delete()) ok = false
            }
            if (folder.exists() && !folder.delete()) ok = false
        }
        return ok
    }

    fun openDownloads(context: Context) {
        if (Build.VERSION.SDK_INT >= 29) context.startActivity(Intent(DownloadManager.ACTION_VIEW_DOWNLOADS))
        else {
            val (uri, mime) = lastLegacyDownload ?: error("Download a file first")
            context.startActivity(Intent(Intent.ACTION_VIEW).setDataAndType(uri, mime)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        }
    }
}

private const val FILE_NAME_MAX_BYTES = 180

/**
 * The last path segment of an untrusted display name without control or format
 * characters, at most [FILE_NAME_MAX_BYTES] of UTF-8. A short extension survives
 * the cut, because the file type is read from it. Null if nothing usable is left.
 */
internal fun safeFileName(name: String): String? {
    val base = name.substringAfterLast('/').substringAfterLast('\\')
    val dot = base.lastIndexOf('.')
    val extension = if (dot > 0 && base.length - dot <= 16) takeFileNameBytes(base.substring(dot), FILE_NAME_MAX_BYTES) else ""
    val stem = if (extension.isEmpty()) base else base.substring(0, dot)
    val safe = takeFileNameBytes(stem, FILE_NAME_MAX_BYTES - extension.toByteArray(Charsets.UTF_8).size) + extension
    return safe.takeIf { it.isNotBlank() && it != "." && it != ".." }
}

private fun takeFileNameBytes(value: String, max: Int): String = buildString {
    var bytes = 0
    var offset = 0
    while (offset < value.length) {
        val codePoint = value.codePointAt(offset)
        offset += Character.charCount(codePoint)
        val type = Character.getType(codePoint)
        if (Character.isISOControl(codePoint) || type == Character.FORMAT.toInt() || type == Character.SURROGATE.toInt()) continue
        bytes += when {
            codePoint < 0x80 -> 1
            codePoint < 0x800 -> 2
            codePoint < 0x10000 -> 3
            else -> 4
        }
        if (bytes > max) return@buildString
        appendCodePoint(codePoint)
    }
}
