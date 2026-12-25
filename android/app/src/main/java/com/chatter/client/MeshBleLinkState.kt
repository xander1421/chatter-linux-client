package com.chatter.client

import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGatt
import android.bluetooth.BluetoothGattCharacteristic
import android.bluetooth.BluetoothGattDescriptor
import android.os.SystemClock
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean

/** ATT link bookkeeping shared by the central and peripheral roles. */
/**
 * How long to wait for a write/notify completion callback before letting the
 * next one through. Only one ATT operation may be outstanding per link; if a
 * completion is ever lost, this stops the link wedging permanently.
 */
private const val OP_TIMEOUT_MS = 2_000L
/** Default ATT MTU before any negotiation, per the Bluetooth spec. */
private const val DEFAULT_MTU = 23

/** 23 − 3. What a link carries until `onMtuChanged` says otherwise. */
internal const val DEFAULT_MAX_WRITE = DEFAULT_MTU - MeshBleBridge.ATT_HEADER

// --- Link state ---------------------------------------------------------------

/**
 * One ATT operation may be outstanding per link. The stack rejects the second
 * one, so we gate ourselves and report the rejection up as a retryable failure
 * rather than letting the packet vanish.
 */
internal class OpGate {
    private val busy = AtomicBoolean(false)
    @Volatile private var since = 0L

    fun tryAcquire(): Boolean {
        if (busy.compareAndSet(false, true)) {
            since = SystemClock.elapsedRealtime()
            return true
        }
        // A completion callback the stack never delivered would wedge this link
        // forever. Reclaim after the timeout: the worst case is one extra write
        // the controller rejects, which the layer above already handles.
        if (SystemClock.elapsedRealtime() - since > OP_TIMEOUT_MS) {
            since = SystemClock.elapsedRealtime()
            return true
        }
        return false
    }

    fun release() {
        busy.set(false)
    }
}

internal sealed interface CentralAttachResult<out G : Any> {
    data object Attached : CentralAttachResult<Nothing>
    data class AlreadyClosed<out G : Any>(
        val gattToClose: G?,
        val wasHandedOut: Boolean,
        val wasAnnounced: Boolean,
    ) : CentralAttachResult<G>
}

internal data class CentralCloseResult<out G : Any>(
    val gattToClose: G?,
    val emitDisconnected: Boolean,
)

/**
 * Synchronized GATT handle and teardown state for one central link incarnation.
 *
 * Generic over the GATT handle type [G] so unit tests can exercise the exact
 * production attach/close/stale-callback state machine on the JVM.
 */
internal open class CentralLinkSlot<G : Any>(val id: String) {
    @Volatile var gatt: G? = null
        private set

    /** True once [nativeOnConnected] has been emitted, i.e. the link is writable. */
    @Volatile var announced = false
    val closed = AtomicBoolean(false)

    @Volatile var watchdog: Runnable? = null
    private var gattClosed = false
    private var handedOut = false

    fun attachGatt(handle: G, timeout: Runnable): CentralAttachResult<G> = synchronized(this) {
        if (closed.get()) {
            val toClose = if (gatt !== handle || !gattClosed) {
                gatt = handle
                gattClosed = true
                handle
            } else {
                null
            }
            CentralAttachResult.AlreadyClosed(
                gattToClose = toClose,
                wasHandedOut = handedOut,
                wasAnnounced = announced,
            )
        } else {
            gatt = handle
            watchdog = timeout
            handedOut = true
            CentralAttachResult.Attached
        }
    }

    fun markHandedOut(): Boolean = synchronized(this) {
        if (closed.get()) return false
        handedOut = true
        true
    }

    /**
     * Accept a GATT handle arriving in `onConnectionStateChange(STATE_CONNECTED)`
     * — including before `connectGatt()` returns on the calling thread.
     */
    fun acceptConnectedGatt(handle: G): Boolean = synchronized(this) {
        if (closed.get()) return false
        val current = gatt
        if (current == null) {
            gatt = handle
            true
        } else {
            current === handle
        }
    }

    fun isMismatchedGatt(handle: G): Boolean = synchronized(this) {
        val current = gatt
        current != null && current !== handle
    }

    fun matchesGatt(handle: G): Boolean = !closed.get() && gatt === handle

    fun tryAnnounce(
        handle: G,
        isStillCurrent: () -> Boolean,
        onAnnounced: () -> Unit,
    ): Boolean = synchronized(this) {
        if (closed.get() || gatt !== handle || announced || !isStillCurrent()) return false
        announced = true
        onAnnounced()
        true
    }

    fun takeWatchdog(): Runnable? = synchronized(this) {
        watchdog.also { watchdog = null }
    }

    fun clearWatchdogIf(timeout: Runnable) = synchronized(this) {
        if (watchdog === timeout) watchdog = null
    }

    fun close(callbackGatt: G? = null): CentralCloseResult<G> = synchronized(this) {
        closed.set(true)
        val emit = handedOut || announced
        val target = gatt ?: callbackGatt
        val toClose = when {
            target != null && !gattClosed -> {
                if (gatt == null) gatt = target
                gattClosed = true
                target
            }
            callbackGatt != null && callbackGatt !== gatt -> callbackGatt
            else -> null
        }
        CentralCloseResult(toClose, emit)
    }
}

internal fun <G : Any, L : CentralLinkSlot<G>> isActiveCentralGatt(
    links: ConcurrentHashMap<String, L>,
    link: L,
    gatt: G,
): Boolean = links[link.id] === link && link.matchesGatt(gatt)

internal fun <G : Any, L : CentralLinkSlot<G>> finishCentralConnect(
    links: ConcurrentHashMap<String, L>,
    link: L,
    gatt: G?,
    timeout: Runnable,
    scheduleWatchdog: (Runnable) -> Unit,
    unscheduleWatchdog: (Runnable) -> Unit,
    closeGatt: (G) -> Unit,
): String? {
    if (gatt == null) {
        links.remove(link.id, link)
        link.close()
        return null
    }
    return when (val attached = link.attachGatt(gatt, timeout)) {
        is CentralAttachResult.Attached -> {
            if (!link.announced) {
                scheduleWatchdog(timeout)
                if (link.closed.get() || link.announced) {
                    link.clearWatchdogIf(timeout)
                    unscheduleWatchdog(timeout)
                }
            }
            link.id
        }
        is CentralAttachResult.AlreadyClosed -> {
            attached.gattToClose?.let(closeGatt)
            links.remove(link.id, link)
            if (attached.wasHandedOut || attached.wasAnnounced) link.id else null
        }
    }
}

internal fun <G : Any, L : CentralLinkSlot<G>> failCentralLink(
    links: ConcurrentHashMap<String, L>,
    link: L,
    closeGatt: (G) -> Unit,
    cancelWatchdog: (L) -> Unit,
    emitDisconnected: (String) -> Unit,
    onRemoved: () -> Unit = {},
): Boolean {
    if (!links.remove(link.id, link)) return false
    onRemoved()
    val result = link.close()
    result.gattToClose?.let(closeGatt)
    cancelWatchdog(link)
    if (result.emitDisconnected) emitDisconnected(link.id)
    return true
}

internal fun <G : Any, L : CentralLinkSlot<G>> disconnectCentralLink(
    links: ConcurrentHashMap<String, L>,
    id: String,
    closeGatt: (G) -> Unit,
    cancelWatchdog: (L) -> Unit,
    emitDisconnected: (String) -> Unit,
): Boolean {
    val link = links.remove(id) ?: return false
    val result = link.close()
    result.gattToClose?.let(closeGatt)
    cancelWatchdog(link)
    if (result.emitDisconnected) emitDisconnected(id)
    return true
}

internal fun <G : Any, L : CentralLinkSlot<G>> dropAllCentralLinks(
    links: ConcurrentHashMap<String, L>,
    closeGatt: (G) -> Unit,
    cancelWatchdog: (L) -> Unit,
    emitDisconnected: (String) -> Unit,
) {
    for ((id, link) in links.entries) {
        if (!links.remove(id, link)) continue
        val result = link.close()
        result.gattToClose?.let(closeGatt)
        cancelWatchdog(link)
        if (result.emitDisconnected) emitDisconnected(id)
    }
}

internal fun <G : Any, L : CentralLinkSlot<G>> handleCentralConnectionStateChange(
    links: ConcurrentHashMap<String, L>,
    link: L,
    gatt: G,
    connectedOk: Boolean,
    onConnected: () -> Unit,
    closeGatt: (G) -> Unit,
    closeStaleGatt: (G) -> Unit,
    cancelWatchdog: (L) -> Unit,
    emitDisconnected: (String) -> Unit,
): Boolean {
    if (connectedOk) {
        if (links[link.id] === link && link.acceptConnectedGatt(gatt)) {
            onConnected()
            return true
        }
        val result = if (link.closed.get()) link.close(gatt) else null
        if (result?.gattToClose != null) {
            closeGatt(result.gattToClose)
        } else {
            closeStaleGatt(gatt)
        }
        return false
    }

    if (link.isMismatchedGatt(gatt)) {
        closeStaleGatt(gatt)
        return false
    }
    if (links.remove(link.id, link)) {
        val result = link.close(gatt)
        if (result.gattToClose != null) {
            closeGatt(result.gattToClose)
        } else {
            closeStaleGatt(gatt)
        }
        cancelWatchdog(link)
        if (result.emitDisconnected) emitDisconnected(link.id)
        return true
    }
    val result = link.close(gatt)
    if (result.gattToClose != null) {
        closeGatt(result.gattToClose)
    } else {
        closeStaleGatt(gatt)
    }
    return false
}

/** A link where we are the central: we connected outward to them. */
internal class CentralLink(
    id: String, val device: BluetoothDevice, val firstWrite: ByteArray?,
) : CentralLinkSlot<BluetoothGatt>(id) {
    val admissionPending = AtomicBoolean(false)
    @Volatile var characteristic: BluetoothGattCharacteristic? = null
    @Volatile var maxWrite = DEFAULT_MAX_WRITE

    /** Discovery is kicked off exactly once, whichever path gets there first. */
    val discoveryStarted = AtomicBoolean(false)
    val gate = OpGate()
}

/**
 * A GATT status as something readable, keeping the number.
 *
 * These constants are not public API — `BluetoothGatt` exposes almost none of
 * them — so they are spelled out here from the stack's own `gatt_api.h`. A
 * bare `status=8` is not actionable, and working out which of these it was
 * has cost hours more than once.
 */
internal fun gattStatusName(status: Int): String {
    val name = when (status) {
        0 -> "success"
        8 -> "GATT_CONN_TIMEOUT (link supervision timed out — peer out of range or asleep)"
        19 -> "GATT_CONN_TERMINATE_PEER_USER (the peer hung up)"
        22 -> "GATT_CONN_TERMINATE_LOCAL_HOST (we hung up)"
        34 -> "GATT_CONN_LMP_TIMEOUT"
        62 -> "GATT_CONN_FAIL_ESTABLISH (never finished connecting)"
        133 -> "GATT_ERROR (the catch-all; usually a stack-level failure)"
        256 -> "GATT_CONN_CANCEL"
        else -> "unmapped"
    }
    return "status=$status $name"
}

internal class PeripheralLink(val id: String, val device: BluetoothDevice) {
    @Volatile var maxWrite = DEFAULT_MAX_WRITE
    @Volatile var announced = false
    val connectedAt = SystemClock.elapsedRealtime()
    @Volatile var admitted = false
    @Volatile var rejected = false
    @Volatile var subscribed = false
    var admissionBeacon: ByteArray? = null

    /**
     * Largest single write this central has made to us. A write of N bytes
     * proves the connection's ATT MTU is at least N + 3, which is the only MTU
     * evidence we get on a connection whose `onMtuChanged` fired for a
     * previous incarnation of this process.
     */
    @Volatile var largestInbound = 0

    /** A delayed [adoptStaleSubscription] check is already queued. */
    val adoptionScheduled = AtomicBoolean(false)
    @Volatile var cccd: ByteArray = BluetoothGattDescriptor.DISABLE_NOTIFICATION_VALUE
    val gate = OpGate()

    /**
     * Frames written to us before Rust had been told this link exists.
     *
     * A remote central connects, writes its announce, and only then enables
     * notifications — and it is that last step which makes the link writable
     * and so the moment we announce it upward. Dropping the writes in between
     * discards exactly the packet that would have introduced the peer, which
     * on a three-device mesh with rotating addresses is most of them.
     *
     * bitchat's own Android server delivers an inbound write unconditionally
     * (`BluetoothGattServerManager.onCharacteristicWriteRequest`). We cannot
     * quite do that — `MeshLink` promises that a Connected link is writable,
     * and it is not writable until the subscription lands — so the frames are
     * held and flushed the instant it becomes announced. Ordering is preserved.
     *
     * Bounded, because an unsubscribed peer that only writes is otherwise a
     * memory leak with a radio attached. Over the cap the oldest frame is
     * dropped: a mesh recovers from a lost announce on the next cadence, and
     * a stalled buffer would be a worse failure than a late one.
     */
    val pendingInbound = ArrayDeque<ByteArray>()
}
