package com.chatter.client

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.PowerManager

/** Headless Decline only; Accept uses an immutable activity PendingIntent. */
class CallActionReceiver : BroadcastReceiver() {
    companion object {
        init { System.loadLibrary("chatter_ui") }
        private const val DECLINE_WAKE_MS = 15_000L
        const val ACTION_DECLINE = "com.chatter.client.CALL_DECLINE"
    }

    /** Blocks until the decline finished; false if it is still running after the time limit. */
    private external fun nativeOnCallAction(callId: String, capability: String): Boolean

    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != ACTION_DECLINE) return
        try {
            val callId = intent.getStringExtra("call_id") ?: return
            val capability = intent.getStringExtra("call_notification_capability") ?: return
            if (callId.isEmpty() || capability.isEmpty()) return
            // In Doze the CPU sleeps as soon as the broadcast ends, before the
            // decline reached the server.
            val lock = context.getSystemService(PowerManager::class.java)
                ?.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "chatter:call-decline")
                ?.also {
                    it.setReferenceCounted(false)
                    it.acquire(DECLINE_WAKE_MS)
                }
            val pending = goAsync()
            Thread({
                var finished = true
                try {
                    finished = nativeOnCallAction(callId, capability)
                } finally {
                    // Still running: the lock's own timeout releases it.
                    if (finished && lock?.isHeld == true) lock.release()
                    pending?.finish()
                }
            }, "ChatterCallDecline").start()
        } catch (_: RuntimeException) {
            // Malformed extras fail closed before any call action.
        }
    }
}
