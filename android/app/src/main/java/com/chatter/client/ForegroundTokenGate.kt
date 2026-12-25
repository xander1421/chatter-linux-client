package com.chatter.client

/**
 * Start/stop intent of a foreground service addressed by token. Android kills
 * the app when a `startForegroundService` request is stopped before the service
 * called `startForeground`, so a stop that wins that race only withdraws the
 * token; the pending `onStartCommand` then promotes and stops itself.
 */
internal class ForegroundTokenGate {
    private var requested = 0L
    private var promoted = 0L

    val busy: Boolean get() = requested != 0L

    fun request(token: Long) {
        requested = token
        promoted = 0L
    }

    fun wants(token: Long): Boolean = token != 0L && token == requested

    /** Called after `startForeground`; false when the request was withdrawn. */
    fun promote(token: Long): Boolean {
        if (!wants(token)) return false
        promoted = token
        return true
    }

    fun isPromoted(token: Long): Boolean = wants(token) && promoted == token

    /** Withdraw the current request; true when `stopService` is safe to call. */
    fun cancel(): Boolean {
        val live = isPromoted(requested)
        requested = 0L
        promoted = 0L
        return live
    }

    /** The service owning [token] ended; a newer request is left alone. */
    fun release(token: Long) {
        if (wants(token)) cancel()
    }
}
