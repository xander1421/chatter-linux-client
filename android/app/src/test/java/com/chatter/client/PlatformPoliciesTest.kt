package com.chatter.client

import java.io.File
import java.nio.file.Files
import java.security.InvalidAlgorithmParameterException
import java.security.KeyStoreException
import java.security.ProviderException
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PlatformPoliciesTest {
    @Test
    fun displayNamesLoseTheirPathAndControlCharacters() {
        assertEquals("x.png", safeFileName("../../x.png"))
        assertEquals("x.png", safeFileName("C:\\dir\\x.png"))
        assertEquals("ab.png", safeFileName("a\n\u202Eb.png"))
        assertNull(safeFileName(".."))
        assertNull(safeFileName("dir/"))
        assertNull(safeFileName("\u0000\n"))
    }

    @Test
    fun longDisplayNamesFitAndKeepTheirExtension() {
        for (letter in listOf("a", "я", "漢", "😀")) {
            val safe = safeFileName(letter.repeat(300) + ".pdf")!!
            assertTrue(safe.toByteArray(Charsets.UTF_8).size <= 180)
            assertTrue(safe.endsWith("$letter.pdf"))
        }
        val noExtension = safeFileName("a." + "b".repeat(400))!!
        assertEquals(180, noExtension.length)
    }

    @Test
    fun onlyPickerAndBackupCopiesAreSwept() {
        val cache = Files.createTempDirectory("cache").toFile()
        try {
            val selection = File(cache, "picked/selection_1").apply { mkdirs() }
            File(selection, "cat.png").writeText("x")
            val backup = File(cache, "message_backup_1.chbk").apply { writeText("x") }
            File(cache, "message_backup_1.txt").writeText("x")
            File(cache, "other").writeText("x")
            assertEquals(setOf(selection, backup), leftoverCopies(cache).toSet())
            assertEquals(emptyList<File>(), leftoverCopies(File(cache, "missing")))
        } finally {
            cache.deleteRecursively()
        }
    }

    @Test
    fun strongBoxRefusalsFallBackButOtherErrorsDoNot() {
        assertTrue(isStrongBoxRefusal(ProviderException("no StrongBox")))
        assertTrue(isStrongBoxRefusal(InvalidAlgorithmParameterException()))
        assertFalse(isStrongBoxRefusal(KeyStoreException()))
    }

    @Test
    fun aPushStartsTheServiceOnlyForASignedInAppInTheBackground() {
        assertTrue(pushNeedsService(signedIn = true, appVisible = false, running = false))
        assertFalse(pushNeedsService(signedIn = false, appVisible = false, running = false))
        assertFalse(pushNeedsService(signedIn = true, appVisible = true, running = false))
        assertFalse(pushNeedsService(signedIn = true, appVisible = false, running = true))
    }

    @Test
    fun keepAliveAlarmSkippedWhenUnifiedPushIsActive() {
        assertTrue(needsKeepAliveAlarm(signedIn = true, stopRequested = false, hasUnifiedPushDistributor = false))
        assertFalse(needsKeepAliveAlarm(signedIn = true, stopRequested = false, hasUnifiedPushDistributor = true))
        assertFalse(needsKeepAliveAlarm(signedIn = true, stopRequested = true, hasUnifiedPushDistributor = false))
        assertFalse(needsKeepAliveAlarm(signedIn = false, stopRequested = false, hasUnifiedPushDistributor = false))
    }

    @Test
    fun keepAliveReceiverSkipsServiceStartWhenCoreAlreadyAlive() {
        assertFalse(keepAliveNeedsServiceStart(signedIn = true, serviceRunning = true, coreReady = true))
        assertTrue(keepAliveNeedsServiceStart(signedIn = true, serviceRunning = false, coreReady = false))
        assertTrue(keepAliveNeedsServiceStart(signedIn = true, serviceRunning = true, coreReady = false))
        assertFalse(keepAliveNeedsServiceStart(signedIn = false, serviceRunning = false, coreReady = false))
    }

    @Test
    fun aPendingResetWinsOverAPendingEndpoint() {
        assertEquals("", pendingPush(true, "https://push.example/up"))
        assertEquals("https://push.example/up", pendingPush(false, "https://push.example/up"))
        assertNull(pendingPush(false, null))
        assertNull(pendingPush(false, ""))
    }
}
