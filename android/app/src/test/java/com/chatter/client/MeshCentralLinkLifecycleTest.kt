package com.chatter.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.ConcurrentHashMap

class MeshCentralLinkLifecycleTest {
    private class FakeGatt(val label: String) {
        var disconnects = 0
        var closes = 0
    }

    private val peerId = "c:AA:BB:CC:DD:EE:FF"

    private fun closeBoth(gatt: FakeGatt) {
        gatt.disconnects += 1
        gatt.closes += 1
    }

    private fun closeOnly(gatt: FakeGatt) {
        gatt.closes += 1
    }

    @Test
    fun disconnectBeforeConnectGattReturnsClosesGattAndSkipsWatchdog() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link

        val scheduled = mutableListOf<Runnable>()
        val unscheduled = mutableListOf<Runnable>()
        val emittedDisconnects = mutableListOf<String>()

        // disconnect() arrives while device.connectGatt() is still in flight (link.gatt == null).
        assertTrue(
            disconnectCentralLink(
                links = links,
                id = peerId,
                closeGatt = ::closeBoth,
                cancelWatchdog = { slot -> slot.takeWatchdog()?.let(unscheduled::add) },
                emitDisconnected = emittedDisconnects::add,
            ),
        )
        assertTrue(link.closed.get())
        assertTrue(links.isEmpty())
        assertTrue(emittedDisconnects.isEmpty())

        // connectGatt() now returns a live client slot; finishCentralConnect must close it
        // immediately and never arm a watchdog.
        val gatt = FakeGatt("gatt-1")
        val watchdog = Runnable {}
        val returnedId = finishCentralConnect(
            links = links,
            link = link,
            gatt = gatt,
            timeout = watchdog,
            scheduleWatchdog = scheduled::add,
            unscheduleWatchdog = unscheduled::add,
            closeGatt = ::closeBoth,
        )

        assertNull(returnedId)
        assertEquals(1, gatt.disconnects)
        assertEquals(1, gatt.closes)
        assertTrue(scheduled.isEmpty())
        assertTrue(links.isEmpty())
    }

    @Test
    fun earlyOnConnectionStateChangeDisconnectBeforeConnectGattReturnsClosesGattOnce() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link

        val gatt = FakeGatt("gatt-early-133")
        val scheduled = mutableListOf<Runnable>()
        val unscheduled = mutableListOf<Runnable>()
        val emittedDisconnects = mutableListOf<String>()

        // Binder delivers STATE_DISCONNECTED (e.g. GATT_ERROR 133) before connectGatt() returns.
        val removed = handleCentralConnectionStateChange(
            links = links,
            link = link,
            gatt = gatt,
            connectedOk = false,
            onConnected = {},
            closeGatt = ::closeBoth,
            closeStaleGatt = ::closeOnly,
            cancelWatchdog = { slot -> slot.takeWatchdog()?.let(unscheduled::add) },
            emitDisconnected = emittedDisconnects::add,
        )

        assertTrue(removed)
        assertTrue(link.closed.get())
        assertTrue(links.isEmpty())
        assertEquals(1, gatt.disconnects)
        assertEquals(1, gatt.closes)
        assertTrue(emittedDisconnects.isEmpty())

        // connectGatt() returns the same gatt afterward; must not double-close or arm watchdog.
        val watchdog = Runnable {}
        val returnedId = finishCentralConnect(
            links = links,
            link = link,
            gatt = gatt,
            timeout = watchdog,
            scheduleWatchdog = scheduled::add,
            unscheduleWatchdog = unscheduled::add,
            closeGatt = ::closeBoth,
        )

        assertNull(returnedId)
        assertEquals(1, gatt.disconnects)
        assertEquals(1, gatt.closes)
        assertTrue(scheduled.isEmpty())
        assertTrue(links.isEmpty())
    }

    @Test
    fun dropAllDuringConnectClosesGattWhenConnectGattReturns() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link

        val emittedDisconnects = mutableListOf<String>()
        dropAllCentralLinks(
            links = links,
            closeGatt = ::closeBoth,
            cancelWatchdog = {},
            emitDisconnected = emittedDisconnects::add,
        )
        assertTrue(links.isEmpty())

        val gatt = FakeGatt("gatt-stop-race")
        val scheduled = mutableListOf<Runnable>()
        val returnedId = finishCentralConnect(
            links = links,
            link = link,
            gatt = gatt,
            timeout = Runnable {},
            scheduleWatchdog = scheduled::add,
            unscheduleWatchdog = {},
            closeGatt = ::closeBoth,
        )

        assertNull(returnedId)
        assertEquals(1, gatt.disconnects)
        assertEquals(1, gatt.closes)
        assertTrue(scheduled.isEmpty())
    }

    @Test
    fun earlyConnectedCallbackBeforeConnectGattReturnsBindsGattAndProceeds() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link

        val gatt = FakeGatt("gatt-fast-connect")
        var connectedInvoked = 0
        val accepted = handleCentralConnectionStateChange(
            links = links,
            link = link,
            gatt = gatt,
            connectedOk = true,
            onConnected = { connectedInvoked += 1 },
            closeGatt = ::closeBoth,
            closeStaleGatt = ::closeOnly,
            cancelWatchdog = {},
            emitDisconnected = {},
        )

        assertTrue(accepted)
        assertEquals(1, connectedInvoked)
        assertSame(gatt, link.gatt)
        assertTrue(isActiveCentralGatt(links, link, gatt))

        val scheduled = mutableListOf<Runnable>()
        val returnedId = finishCentralConnect(
            links = links,
            link = link,
            gatt = gatt,
            timeout = Runnable {},
            scheduleWatchdog = scheduled::add,
            unscheduleWatchdog = {},
            closeGatt = ::closeBoth,
        )
        assertEquals(peerId, returnedId)
        assertEquals(1, scheduled.size)
        assertEquals(0, gatt.closes)
    }

    @Test
    fun staleCallbacksAndWatchdogDoNotRemoveReplacementLinkToSameMac() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val emittedDisconnects = mutableListOf<String>()
        val cancelledWatchdogs = mutableListOf<Runnable>()

        // Incarnation 1 connects and is then disconnected.
        val link1 = CentralLinkSlot<FakeGatt>(peerId)
        val gatt1 = FakeGatt("gatt-old")
        val watchdog1 = Runnable {}
        links[peerId] = link1
        assertEquals(
            peerId,
            finishCentralConnect(
                links = links,
                link = link1,
                gatt = gatt1,
                timeout = watchdog1,
                scheduleWatchdog = {},
                unscheduleWatchdog = {},
                closeGatt = ::closeBoth,
            ),
        )
        assertTrue(
            disconnectCentralLink(
                links = links,
                id = peerId,
                closeGatt = ::closeBoth,
                cancelWatchdog = { slot -> slot.takeWatchdog()?.let(cancelledWatchdogs::add) },
                emitDisconnected = emittedDisconnects::add,
            ),
        )
        assertEquals(listOf(peerId), emittedDisconnects)
        assertEquals(1, gatt1.closes)
        emittedDisconnects.clear()
        cancelledWatchdogs.clear()

        // Incarnation 2 replaces it for the exact same MAC address.
        val link2 = CentralLinkSlot<FakeGatt>(peerId)
        val gatt2 = FakeGatt("gatt-replacement")
        val watchdog2 = Runnable {}
        links[peerId] = link2
        assertEquals(
            peerId,
            finishCentralConnect(
                links = links,
                link = link2,
                gatt = gatt2,
                timeout = watchdog2,
                scheduleWatchdog = {},
                unscheduleWatchdog = {},
                closeGatt = ::closeBoth,
            ),
        )

        // 1. Stale STATE_DISCONNECTED from incarnation 1 must leave link2 intact AND still close gatt1.
        val staleDisconnectRemoved = handleCentralConnectionStateChange(
            links = links,
            link = link1,
            gatt = gatt1,
            connectedOk = false,
            onConnected = {},
            closeGatt = ::closeBoth,
            closeStaleGatt = ::closeOnly,
            cancelWatchdog = { slot -> slot.takeWatchdog()?.let(cancelledWatchdogs::add) },
            emitDisconnected = emittedDisconnects::add,
        )
        assertFalse(staleDisconnectRemoved)
        assertSame(link2, links[peerId])
        assertFalse(link2.closed.get())
        assertEquals(0, gatt2.closes)
        assertEquals(2, gatt1.closes)
        assertTrue(emittedDisconnects.isEmpty())
        assertTrue(cancelledWatchdogs.isEmpty())

        // 2. Stale STATE_CONNECTED from incarnation 1 must not hijack link2 and must close gatt1.
        var staleConnectedCalled = false
        val staleConnectAccepted = handleCentralConnectionStateChange(
            links = links,
            link = link1,
            gatt = gatt1,
            connectedOk = true,
            onConnected = { staleConnectedCalled = true },
            closeGatt = ::closeBoth,
            closeStaleGatt = ::closeOnly,
            cancelWatchdog = {},
            emitDisconnected = emittedDisconnects::add,
        )
        assertFalse(staleConnectAccepted)
        assertFalse(staleConnectedCalled)
        assertSame(link2, links[peerId])
        assertEquals(3, gatt1.closes)

        // 3. Stale 20s watchdog calling failCentralLink(link1) must NOT remove link2.
        assertFalse(
            failCentralLink(
                links = links,
                link = link1,
                closeGatt = ::closeBoth,
                cancelWatchdog = { slot -> slot.takeWatchdog()?.let(cancelledWatchdogs::add) },
                emitDisconnected = emittedDisconnects::add,
            ),
        )
        assertSame(link2, links[peerId])
        assertFalse(link2.closed.get())
        assertEquals(0, gatt2.closes)
        assertTrue(emittedDisconnects.isEmpty())

        // 4. Stale GATT callbacks (MTU, services, descriptor, characteristic, write) are all rejected.
        assertFalse(isActiveCentralGatt(links, link1, gatt1))
        assertFalse(isActiveCentralGatt(links, link2, gatt1))
        assertTrue(isActiveCentralGatt(links, link2, gatt2))

        // 5. Mismatched gatt1 delivered against link2 directly still leaves link2 alive and closes gatt1.
        assertFalse(
            handleCentralConnectionStateChange(
                links = links,
                link = link2,
                gatt = gatt1,
                connectedOk = false,
                onConnected = {},
                closeGatt = ::closeBoth,
                closeStaleGatt = ::closeOnly,
                cancelWatchdog = {},
                emitDisconnected = emittedDisconnects::add,
            ),
        )
        assertSame(link2, links[peerId])
        assertFalse(link2.closed.get())
        assertEquals(0, gatt2.closes)
        assertEquals(4, gatt1.closes)
        assertTrue(emittedDisconnects.isEmpty())
    }

    @Test
    fun staleDisconnectWhileReplacementHasNullGattDoesNotKillReplacement() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link1 = CentralLinkSlot<FakeGatt>(peerId)
        val gatt1 = FakeGatt("gatt-old")
        links[peerId] = link1
        finishCentralConnect(links, link1, gatt1, Runnable {}, {}, {}, ::closeBoth)
        disconnectCentralLink(links, peerId, ::closeBoth, {}, {})

        // Replacement link2 is inserted before connectGatt() returns, so link2.gatt is still null.
        val link2 = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link2
        assertNull(link2.gatt)

        val emitted = mutableListOf<String>()
        assertFalse(
            handleCentralConnectionStateChange(
                links = links,
                link = link1,
                gatt = gatt1,
                connectedOk = false,
                onConnected = {},
                closeGatt = ::closeBoth,
                closeStaleGatt = ::closeOnly,
                cancelWatchdog = {},
                emitDisconnected = emitted::add,
            ),
        )
        assertSame(link2, links[peerId])
        assertFalse(link2.closed.get())
        assertTrue(emitted.isEmpty())
        assertEquals(2, gatt1.closes)
    }

    @Test
    fun refusedConnectGattDoesNotRemoveReplacementLink() {
        val links = ConcurrentHashMap<String, CentralLinkSlot<FakeGatt>>()
        val link1 = CentralLinkSlot<FakeGatt>(peerId)
        val link2 = CentralLinkSlot<FakeGatt>(peerId)
        links[peerId] = link2

        val result = finishCentralConnect(
            links = links,
            link = link1,
            gatt = null,
            timeout = Runnable {},
            scheduleWatchdog = {},
            unscheduleWatchdog = {},
            closeGatt = ::closeBoth,
        )

        assertNull(result)
        assertSame(link2, links[peerId])
        assertFalse(link2.closed.get())
    }
}
