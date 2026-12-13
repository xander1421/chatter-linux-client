package com.chatter.client

import android.bluetooth.le.ScanSettings.SCAN_MODE_BALANCED
import android.bluetooth.le.ScanSettings.SCAN_MODE_LOW_LATENCY
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MeshScanVisibilityTest {
    @Test fun continuousScanTracksFocusWithoutDuplicateRestarts() {
        val scan = MeshScanVisibility()
        var active = scan.requestedMode(null)
        assertEquals(SCAN_MODE_BALANCED, active)
        val replacements = mutableListOf<Int>()
        scan.onChange = {
            scan.requestedMode(active)?.let {
                replacements.add(it)
                active = it
            }
        }
        scan.visible = true
        scan.visible = true
        scan.visible = false
        assertEquals(listOf(SCAN_MODE_LOW_LATENCY, SCAN_MODE_BALANCED), replacements)
    }

    @Test fun deferredRestartUsesLatestVisibilityAndNextDutyWindowStartsFresh() {
        val scan = MeshScanVisibility()
        scan.visible = true
        assertEquals(SCAN_MODE_LOW_LATENCY, scan.requestedMode(SCAN_MODE_BALANCED))
        scan.visible = false
        assertNull(scan.requestedMode(SCAN_MODE_BALANCED))
        assertEquals(SCAN_MODE_BALANCED, scan.requestedMode(null))
    }
}
