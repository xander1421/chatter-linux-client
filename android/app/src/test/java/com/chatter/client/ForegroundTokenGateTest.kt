package com.chatter.client

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ForegroundTokenGateTest {
    @Test
    fun stopBeforePromotionWithdrawsTheStartWithoutStoppingTheService() {
        val gate = ForegroundTokenGate()
        gate.request(1)
        // stopService here would crash the app: startForeground has not run.
        assertFalse(gate.cancel())
        assertFalse(gate.busy)
        assertFalse(gate.promote(1))
    }

    @Test
    fun promotedServiceIsStoppedDirectly() {
        val gate = ForegroundTokenGate()
        gate.request(1)
        assertFalse(gate.isPromoted(1))
        assertTrue(gate.promote(1))
        assertTrue(gate.isPromoted(1))
        assertTrue(gate.cancel())
    }

    @Test
    fun aStaleStartNeitherRunsNorDisturbsTheNewerOne() {
        val gate = ForegroundTokenGate()
        gate.request(1)
        gate.cancel()
        gate.request(2)
        assertFalse(gate.promote(1))
        gate.release(1)
        assertTrue(gate.wants(2))
        assertTrue(gate.promote(2))
        gate.release(1)
        assertTrue(gate.isPromoted(2))
    }

    @Test
    fun aMissingTokenIsNeverWanted() {
        val gate = ForegroundTokenGate()
        assertFalse(gate.promote(0))
        assertFalse(gate.cancel())
    }
}
