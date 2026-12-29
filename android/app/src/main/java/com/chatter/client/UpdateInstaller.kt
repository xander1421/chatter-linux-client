package com.chatter.client

import android.app.ActivityOptions
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.widget.Toast
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.Executors

/** Final Android gate after Rust verified the signed manifest and APK digest. */
object UpdateInstaller {
    private val worker = Executors.newSingleThreadExecutor()

    fun isPlayInstalled(context: Context): Boolean = try {
        val source = if (Build.VERSION.SDK_INT >= 30) {
            context.packageManager.getInstallSourceInfo(context.packageName).installingPackageName
        } else {
            @Suppress("DEPRECATION")
            context.packageManager.getInstallerPackageName(context.packageName)
        }
        source == "com.android.vending"
    } catch (error: Exception) {
        android.util.Log.w("UpdateInstaller", "could not read install source", error)
        true
    }

    fun start(activity: MainActivity, path: String, versionCode: Long): Boolean {
        if (isPlayInstalled(activity)) return false
        android.util.Log.i("UpdateInstaller", "verified update installer handoff requested")
        if (!activity.packageManager.canRequestPackageInstalls()) {
            activity.runOnUiThread {
                activity.startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES,
                    Uri.parse("package:${activity.packageName}")))
                Toast.makeText(activity, "Allow installs from Chatter, then tap Update again", Toast.LENGTH_LONG).show()
            }
            return false
        }
        worker.execute {
            try {
                val apk = File(path).canonicalFile
                val privateDir = File(activity.filesDir, "data/updates").canonicalFile
                require(apk.parentFile == privateDir && apk.isFile) { "Update is outside private staging" }
                val manager = activity.packageManager
                val archive = if (Build.VERSION.SDK_INT >= 33) {
                    manager.getPackageArchiveInfo(apk.path,
                        PackageManager.PackageInfoFlags.of(PackageManager.GET_SIGNING_CERTIFICATES.toLong()))
                } else {
                    @Suppress("DEPRECATION")
                    manager.getPackageArchiveInfo(apk.path,
                        if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES
                        else PackageManager.GET_SIGNATURES)
                } ?: error("Downloaded APK is invalid")
                require(archive.packageName == activity.packageName) { "Update package ID differs" }
                val installed = if (Build.VERSION.SDK_INT >= 33) {
                    manager.getPackageInfo(activity.packageName,
                        PackageManager.PackageInfoFlags.of(PackageManager.GET_SIGNING_CERTIFICATES.toLong()))
                } else {
                    @Suppress("DEPRECATION")
                    manager.getPackageInfo(activity.packageName,
                        if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES
                        else PackageManager.GET_SIGNATURES)
                }
                fun code(info: android.content.pm.PackageInfo): Long =
                    if (Build.VERSION.SDK_INT >= 28) info.longVersionCode else info.versionCode.toLong()
                require(code(archive) == versionCode) { "Update version differs from signed manifest" }
                require(code(archive) > code(installed)) { "Update version is not newer" }
                fun signerDigests(info: android.content.pm.PackageInfo): List<String> {
                    val signatures = if (Build.VERSION.SDK_INT >= 28)
                        info.signingInfo?.apkContentsSigners?.toList() ?: emptyList()
                    else info.signatures?.toList() ?: emptyList()
                    return signatures.map {
                        MessageDigest.getInstance("SHA-256").digest(it.toByteArray())
                            .joinToString("") { byte -> "%02x".format(byte) }
                    }.sorted()
                }
                val installedSigners = signerDigests(installed)
                require(installedSigners.isNotEmpty()) { "Installed app signing certificate is missing" }
                val archiveSigners = signerDigests(archive)
                if (archiveSigners.isEmpty()) {
                    // Android 10 returns no signer info for a downloaded archive that
                    // carries only a v2 signature (S9, ui161 -> ui162). The package
                    // installer still refuses an update not signed by the installed
                    // app's key (INSTALL_FAILED_UPDATE_INCOMPATIBLE), so continuity is
                    // enforced there; this early check is the defence in depth.
                    android.util.Log.w("UpdateInstaller",
                        "archive signers unavailable on API ${Build.VERSION.SDK_INT}; relying on installer signer check")
                } else {
                    require(archiveSigners == installedSigners) {
                        "Update APK signing certificate differs from installed app"
                    }
                }
                val installer = manager.packageInstaller
                val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL)
                params.setAppPackageName(activity.packageName)
                params.setSize(apk.length())
                val sessionId = installer.createSession(params)
                try {
                    installer.openSession(sessionId).use { session ->
                        session.openWrite("base.apk", 0, apk.length()).use { output ->
                            apk.inputStream().use { it.copyTo(output) }
                            session.fsync(output)
                        }
                        val intent = Intent(activity, UpdateInstallReceiver::class.java)
                        val pending = PendingIntent.getBroadcast(activity, sessionId, intent,
                            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE)
                        session.commit(pending.intentSender)
                        android.util.Log.i("UpdateInstaller", "update handed to system installer")
                    }
                } catch (error: Exception) {
                    installer.abandonSession(sessionId)
                    throw error
                }
            } catch (error: Exception) {
                android.util.Log.w("UpdateInstaller", "update install refused before the system installer", error)
                activity.runOnUiThread {
                    Toast.makeText(activity, error.message ?: "Update install failed", Toast.LENGTH_LONG).show()
                }
                UpdateInstallReceiver.reportFailure(error.message ?: "")
            }
        }
        return true
    }
}

class UpdateInstallReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val notifications = context.getSystemService(NotificationManager::class.java)
        if (intent.action == ACTION_DISMISSED) {
            reportFailure("")
            return
        }
        val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)
        if (status == PackageInstaller.STATUS_PENDING_USER_ACTION) {
            android.util.Log.i("UpdateInstaller", "system installer needs user confirmation")
            val confirmation = if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra(Intent.EXTRA_INTENT, Intent::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra<Intent>(Intent.EXTRA_INTENT)
            }
            if (confirmation == null) {
                reportFailure("")
                return
            }
            confirmation.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            // Android 10+ drops a background activity start without an exception.
            val opened = MessagingService.appVisible && try {
                context.startActivity(confirmation)
                true
            } catch (error: Exception) {
                android.util.Log.w("UpdateInstaller", "install confirmation could not open", error)
                false
            }
            if (!opened && !notifyConfirmation(context, notifications, confirmation)) reportFailure("")
            return
        }
        notifications.cancel(CONFIRM_ID)
        if (status == PackageInstaller.STATUS_SUCCESS) {
            android.util.Log.i("UpdateInstaller", "system installer completed update")
        } else {
            val reason = intent.getStringExtra(PackageInstaller.EXTRA_STATUS_MESSAGE)
            Toast.makeText(context, reason ?: "Update install failed", Toast.LENGTH_LONG).show()
            android.util.Log.w("UpdateInstaller", "system installer status $status: $reason")
            reportFailure(reason ?: "")
        }
    }

    /** Offer the confirmation as a notification; false if the user would not see it. */
    private fun notifyConfirmation(context: Context, notifications: NotificationManager, confirmation: Intent): Boolean = try {
        notifications.createNotificationChannel(
            NotificationChannel(CONFIRM_CHANNEL, "App updates", NotificationManager.IMPORTANCE_HIGH))
        val options = if (Build.VERSION.SDK_INT >= 34) {
            @Suppress("DEPRECATION")
            ActivityOptions.makeBasic().setPendingIntentCreatorBackgroundActivityStartMode(
                ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED).toBundle()
        } else null
        val open = PendingIntent.getActivity(context, CONFIRM_ID, confirmation,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE, options)
        // Swiping it away must not leave the update pill waiting forever.
        val dismissed = PendingIntent.getBroadcast(context, CONFIRM_ID,
            Intent(context, UpdateInstallReceiver::class.java).setAction(ACTION_DISMISSED),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
        notifications.notify(CONFIRM_ID, Notification.Builder(context, CONFIRM_CHANNEL)
            .setSmallIcon(R.drawable.ic_stat_chatter)
            .setColor(0xFF2DD4BF.toInt())
            .setContentTitle("Chatter update ready")
            .setContentText("Tap to install")
            .setContentIntent(open).setDeleteIntent(dismissed).setAutoCancel(true).build())
        notifications.areNotificationsEnabled() &&
            notifications.getNotificationChannel(CONFIRM_CHANNEL)?.importance != NotificationManager.IMPORTANCE_NONE
    } catch (error: Exception) {
        android.util.Log.w("UpdateInstaller", "install confirmation notification failed", error)
        false
    }

    companion object {
        private const val ACTION_DISMISSED = "com.chatter.client.UPDATE_CONFIRM_DISMISSED"
        private const val CONFIRM_CHANNEL = "chatter_update"
        private const val CONFIRM_ID = 0x5550

        /** Put the sidebar update pill into its error state with [reason]. */
        fun reportFailure(reason: String) {
            // The library is loaded whenever an update was started from the app.
            try { nativeOnInstallFailed(reason) } catch (_: UnsatisfiedLinkError) {}
        }

        @JvmStatic
        private external fun nativeOnInstallFailed(reason: String)
    }
}
