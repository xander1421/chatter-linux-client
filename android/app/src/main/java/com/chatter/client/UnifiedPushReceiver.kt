package com.chatter.client

import android.content.Context
import android.content.Intent
import android.os.Build
import android.util.Log
import org.unifiedpush.android.connector.MessagingReceiver
import org.unifiedpush.android.connector.UnifiedPush
import java.util.concurrent.Executors

/**
 * Receives UnifiedPush events from a distributor app (e.g. ntfy) and bridges
 * them into the Rust core. Once the user has picked a distributor the core drops
 * its own ntfy SSE socket (the battery win); until then, and with none
 * installed, none of this fires and Chatter keeps its own socket (the default,
 * Signal-style path). A distributor sees when wakes arrive, so it is never
 * enrolled without the user choosing it.
 *
 * The native methods are no-ops if the core process is not yet running; a wake
 * additionally boots MessagingService so a cold process catches up via its inbox
 * poll. An endpoint is kept until the server took it (see [flushPending]).
 */
class UnifiedPushReceiver : MessagingReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (Build.VERSION.SDK_INT >= 34 &&
            !trustedSender(sentFromPackage, UnifiedPush.getSavedDistributor(context), context.packageName)
        ) {
            Log.w(TAG, "UnifiedPush broadcast from another app ignored")
            return
        }
        // Shield uses neither the endpoint nor its wakes. The rest still goes to
        // the connector, and flushReset waits for Shield to end.
        if (intent.action in SHIELD_BLOCKED && shieldEnabled()) return
        super.onReceive(context, intent)
    }

    override fun onNewEndpoint(context: Context, endpoint: String, instance: String) {
        Log.i(TAG, "UnifiedPush endpoint received")
        // One that raced a sign-out belongs to the previous account.
        val prefs = prefs(context)
        if (!MessagingService.wasSignedIn(context) || consentedDistributor(
                UnifiedPush.getSavedDistributor(context), prefs.getString(CONSENTED, null)) == null) return
        // A reset still waiting would clear this new endpoint.
        prefs.edit().putString(PENDING_ENDPOINT, endpoint).remove(RESET_PENDING).commit()
        // Make sure the core is running so it can register the endpoint and
        // suppress its own socket.
        MessagingService.startForPush(context)
        flushPending(context)
    }

    override fun onMessage(context: Context, message: ByteArray, instance: String) {
        if (!MessagingService.wasSignedIn(context)) return
        // Boot the core (if the process was killed) so its inbox poll runs; the
        // native nudge coalesces with it when the core is already up.
        MessagingService.startForPush(context)
        // Without a foreground service the process may be frozen as soon as the
        // broadcast ends, so hold it until the catch-up has been handed over.
        val pending = goAsync()
        Thread({
            try {
                withNative { nativeOnMessage() }
            } finally {
                pending?.finish()
            }
        }, "ChatterPushWake").start()
    }

    override fun onRegistrationFailed(context: Context, instance: String) {
        Log.w(TAG, "UnifiedPush registration failed")
        reset(context)
    }

    override fun onUnregistered(context: Context, instance: String) {
        Log.i(TAG, "UnifiedPush unregistered")
        reset(context)
    }

    companion object {
        private const val TAG = "UnifiedPushReceiver"

        private const val PREFS = "unified_push"
        private const val DECLINED = "declined_distributors"
        private const val CONSENTED = "consented_distributor"
        private const val RESET_PENDING = "reset_pending"
        private const val PENDING_ENDPOINT = "pending_endpoint"
        // One thread, so a reset and a new endpoint reach the server in order.
        private val worker = Executors.newSingleThreadExecutor { task ->
            Thread(task, "ChatterPushRegistration").apply { isDaemon = true }
        }
        private val SHIELD_BLOCKED = setOf(
            "org.unifiedpush.android.connector.MESSAGE",
            "org.unifiedpush.android.connector.NEW_ENDPOINT",
        )

        /**
         * Run a native call from a broadcast that may have started the process,
         * where nothing has loaded the library yet. Null if it is unavailable.
         */
        private fun <T> withNative(call: () -> T): T? = try {
            System.loadLibrary("chatter_ui")
            call()
        } catch (e: UnsatisfiedLinkError) {
            Log.w(TAG, "UnifiedPush native bridge unavailable", e)
            null
        }

        private fun shieldEnabled(): Boolean = withNative { nativeShieldEnabled() } ?: true

        /** Clear the server endpoint now, or as soon as [flushPending] can. */
        private fun reset(context: Context) {
            prefs(context).edit().putBoolean(RESET_PENDING, true).remove(PENDING_ENDPOINT).commit()
            flushPending(context)
        }

        private fun prefs(context: Context) = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

        /**
         * The saved distributor if the user picked it in [MainActivity]'s
         * prompt, else null. A distributor saved without that consent (builds
         * before the prompt enrolled the first one installed) is unregistered
         * here, and the user is asked like on a fresh install; the server
         * endpoint and the core's flag are cleared by [flushPending].
         */
        private fun chosenDistributor(context: Context): String? {
            val saved = UnifiedPush.getAckDistributor(context)
            val chosen = consentedDistributor(saved, prefs(context).getString(CONSENTED, null))
            if (saved != null && chosen == null) {
                Log.i(TAG, "UnifiedPush distributor saved without consent; unregistering")
                UnifiedPush.unregisterApp(context)
                prefs(context).edit().putBoolean(RESET_PENDING, true).remove(PENDING_ENDPOINT).commit()
            }
            return chosen
        }

        /** True when a consented UnifiedPush distributor is active and Shield is off. */
        fun hasActiveDistributor(context: Context): Boolean =
            !shieldEnabled() && chosenDistributor(context) != null

        /**
         * Re-register with the distributor the user chose, if any. Never picks
         * one. Safe to call repeatedly (register is idempotent per distributor).
         * Shield never contacts a distributor.
         */
        fun registerIfChosen(context: Context) {
            if (shieldEnabled()) return
            try {
                if (chosenDistributor(context) != null) UnifiedPush.registerApp(context)
            } catch (e: Throwable) {
                Log.w(TAG, "UnifiedPush register failed", e)
            }
            flushPending(context)
        }

        /**
         * Hand the core a pending reset (clear the server endpoint, go back to
         * its own socket) or a pending endpoint. Either stays pending until the
         * core is up, out of Shield, and the server accepted it.
         */
        fun flushPending(context: Context) {
            val prefs = prefs(context.applicationContext)
            if (pendingPush(prefs.getBoolean(RESET_PENDING, false), prefs.getString(PENDING_ENDPOINT, null)) == null) return
            worker.execute {
                // Read again: a sign-out or new choice may have run meanwhile.
                val push = pendingPush(prefs.getBoolean(RESET_PENDING, false), prefs.getString(PENDING_ENDPOINT, null))
                if (push == null || shieldEnabled()) return@execute
                if (push.isEmpty()) {
                    if (withNative { nativeResetEndpoint() } == true) prefs.edit().remove(RESET_PENDING).commit()
                } else if (withNative { nativeOnEndpoint(push) } == true &&
                    prefs.getString(PENDING_ENDPOINT, null) == push) {
                    prefs.edit().remove(PENDING_ENDPOINT).commit()
                }
            }
        }

        /** Installed distributors the user has not been asked about yet. */
        fun distributorsToOffer(context: Context): List<String> = try {
            pickableDistributors(
                chosenDistributor(context),
                UnifiedPush.getDistributors(context),
                prefs(context).getStringSet(DECLINED, emptySet()).orEmpty(),
            )
        } catch (e: Throwable) {
            Log.w(TAG, "UnifiedPush distributor lookup failed", e)
            emptyList()
        }

        /** The user picked [distributor]: record the consent, save it and register. */
        fun choose(context: Context, distributor: String) {
            // The new endpoint replaces any one a pending reset would clear.
            prefs(context).edit()
                .putString(CONSENTED, distributor)
                .remove(RESET_PENDING)
                .commit()
            try {
                UnifiedPush.saveDistributor(context, distributor)
                UnifiedPush.registerApp(context)
            } catch (e: Throwable) {
                Log.w(TAG, "UnifiedPush enable failed", e)
            }
        }

        /** The user kept Chatter's own socket: do not ask about these again. */
        fun decline(context: Context, distributors: List<String>) {
            val prefs = prefs(context)
            val declined = prefs.getStringSet(DECLINED, emptySet()).orEmpty() + distributors
            prefs.edit().putStringSet(DECLINED, declined).apply()
        }

        /** Implemented in Rust. Blocks; true once the server cleared the endpoint. */
        @JvmStatic
        private external fun nativeResetEndpoint(): Boolean

        /** Implemented in Rust. Blocks; true once the server registered [endpoint]. */
        @JvmStatic
        private external fun nativeOnEndpoint(endpoint: String): Boolean

        /** Implemented in Rust. Blocks until the inbox catch-up was started. */
        @JvmStatic
        private external fun nativeOnMessage()

        @JvmStatic
        private external fun nativeShieldEnabled(): Boolean

        /**
         * Sign-out or wipe: leave the distributor and forget the consent, so
         * neither reaches the next account. The caller runs [flushPending] if
         * the core is to clear the server endpoint too.
         */
        fun disable(context: Context) {
            val prefs = prefs(context)
            if (UnifiedPush.getSavedDistributor(context) == null && !prefs.contains(CONSENTED) &&
                !prefs.contains(PENDING_ENDPOINT)) return
            prefs.edit().remove(CONSENTED).remove(PENDING_ENDPOINT).putBoolean(RESET_PENDING, true).commit()
            try {
                UnifiedPush.unregisterApp(context)
            } catch (e: Throwable) {
                Log.w(TAG, "UnifiedPush disable failed", e)
            }
        }
    }
}

/**
 * Which distributors to offer: none once one is chosen, otherwise every
 * installed one the user has not already declined.
 */
internal fun pickableDistributors(
    chosen: String?,
    installed: List<String>,
    declined: Set<String>,
): List<String> = if (chosen != null) emptyList() else installed.filterNot { it in declined }

/** What to hand the core next: "" for a reset, which wins over an endpoint, or null for nothing. */
internal fun pendingPush(reset: Boolean, endpoint: String?): String? =
    if (reset) "" else endpoint?.takeIf { it.isNotEmpty() }

/** [saved] counts as chosen only if it is the distributor the user consented to. */
internal fun consentedDistributor(saved: String?, consented: String?): String? =
    saved?.takeIf { it == consented }

/**
 * [sender] is null when the distributor does not share its identity; the
 * connector's registration token is then the only check. The connector also
 * broadcasts UNREGISTERED from our [own] package, after dropping the distributor.
 */
internal fun trustedSender(sender: String?, distributor: String?, own: String): Boolean =
    sender == null || sender == distributor || sender == own
