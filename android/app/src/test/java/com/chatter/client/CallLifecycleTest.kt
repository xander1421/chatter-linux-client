package com.chatter.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CallLifecycleTest {
    @Test
    fun configChangePreservesActiveCallRouterAndStopsIdleService() {
        assertEquals(
            CallAudioDestroyAction.KEEP_ACTIVE,
            callAudioActionOnDestroy(
                isFinishing = false,
                isChangingConfigurations = true,
                routerActive = true,
            ),
        )
        assertEquals(
            CallAudioDestroyAction.STOP_IDLE_SERVICE,
            callAudioActionOnDestroy(
                isFinishing = false,
                isChangingConfigurations = true,
                routerActive = false,
            ),
        )
        // Non-finishing background destroy during an active call preserves the call too.
        assertEquals(
            CallAudioDestroyAction.KEEP_ACTIVE,
            callAudioActionOnDestroy(
                isFinishing = false,
                isChangingConfigurations = false,
                routerActive = true,
            ),
        )
    }

    @Test
    fun finishingActivityTearsDownCallRouterAndService() {
        assertEquals(
            CallAudioDestroyAction.STOP_ROUTER,
            callAudioActionOnDestroy(
                isFinishing = true,
                isChangingConfigurations = false,
                routerActive = true,
            ),
        )
        assertEquals(
            CallAudioDestroyAction.STOP_ROUTER,
            callAudioActionOnDestroy(
                isFinishing = true,
                isChangingConfigurations = false,
                routerActive = false,
            ),
        )
        // Finishing due to a configuration change still preserves the active call.
        assertEquals(
            CallAudioDestroyAction.KEEP_ACTIVE,
            callAudioActionOnDestroy(
                isFinishing = true,
                isChangingConfigurations = true,
                routerActive = true,
            ),
        )
    }

    @Test
    fun stopBeforeStartCommandPreventsZombieForegroundService() {
        val gate = CallMediaServiceGate()
        assertTrue(gate.requestStart())
        assertTrue(gate.desired)

        // Hangup / Activity finish fires stop() before Android delivers onStartCommand().
        gate.requestStop()
        assertFalse(gate.desired)

        // When onStartCommand() subsequently runs, it must tear down immediately.
        assertFalse(gate.onStartCommandDelivered())
        assertFalse(gate.running)
    }

    @Test
    fun duplicateStartsCoalesceAndRapidRestartAfterStopReLaunches() {
        val gate = CallMediaServiceGate()
        assertTrue(gate.requestStart())
        assertTrue(gate.onStartCommandDelivered())
        assertTrue(gate.running)

        // Repeated start while running does not queue duplicate intents.
        assertFalse(gate.requestStart())

        // Stop followed immediately by a new call start (before onDestroy) must re-launch.
        gate.requestStop()
        assertTrue(gate.requestStart())
        assertTrue(gate.onStartCommandDelivered())

        gate.onReleased()
        assertFalse(gate.running)
        assertTrue(gate.requestStart())
    }
}
