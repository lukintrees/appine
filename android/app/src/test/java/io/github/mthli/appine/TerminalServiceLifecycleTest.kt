package io.github.mthli.appine

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.Closeable
import java.util.concurrent.Executors
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

class TerminalServiceLifecycleTest {
    private class Fixture {
        var held = true
        val events = mutableListOf<String>()
        val stopped = LinkedBlockingQueue<Pair<Long, String>>()
        val lifecycle = ServiceLifecycle(::updateWakeLock)

        private fun updateWakeLock() {
            held = lifecycle.wantsWakeLock(RunPolicy.ALWAYS, machine = 0, switching = false) { false }
            events += "wake lock $held"
        }

        fun recordStop(handle: Long) {
            stopped.add(handle to Thread.currentThread().name)
        }

        fun awaitStop(): Pair<Long, String>? = stopped.poll(5, TimeUnit.SECONDS)

        fun completeExit(hasRestore: Boolean, hasListeners: Boolean) {
            lifecycle.completeExit(
                hasRestore, hasListeners,
                clearTabs = { events += "clear tabs" },
                startOrImport = { events += "start or import" },
                stopSelf = { events += "stop self" },
            )
        }
    }

    private fun shutdownWorker() = Executors.newSingleThreadExecutor().apply { shutdown() }

    @Test
    fun destroyedReplaceAndRestartDropTheirContinuations() {
        val worker = shutdownWorker()
        for (distro in listOf(null, Rootfs.Distro.ALPINE)) {
            for (exiting in listOf(false, true)) {
                val f = Fixture()
                f.lifecycle.transitioning = true
                f.lifecycle.exiting = exiting
                f.lifecycle.destroyed = true

                f.lifecycle.completeTransition(distro, start = { error("unexpected start") }, finishExit = {
                    worker.execute { error("unexpected exit") }
                })

                assertFalse(f.lifecycle.transitioning)
                assertFalse(f.held)
                assertEquals(listOf("wake lock false"), f.events)
            }
        }
    }

    @Test
    fun liveReplacementImportsEvenDuringExitAndRestartHonorsExit() {
        fun checkTransition(distro: Rootfs.Distro?, exiting: Boolean, expected: String) {
            val f = Fixture()
            f.lifecycle.transitioning = true
            f.lifecycle.exiting = exiting
            f.lifecycle.completeTransition(
                distro,
                start = {
                    assertFalse(f.lifecycle.transitioning)
                    f.events += "start $it"
                },
                finishExit = {
                    assertFalse(f.lifecycle.transitioning)
                    f.events += "exit $it"
                },
            )
            assertEquals(listOf(expected), f.events)
        }
        checkTransition(null, exiting = false, "start null")
        checkTransition(null, exiting = true, "exit 0")
        checkTransition(Rootfs.Distro.ALPINE, exiting = false, "start ALPINE")
        checkTransition(Rootfs.Distro.ALPINE, exiting = true, "start ALPINE")
    }

    @Test
    fun exitPostedBeforeDestructionLeavesTabsAndReturningListenerAlone() {
        for (hasListeners in listOf(false, true)) {
            val f = Fixture()
            f.lifecycle.exiting = true
            var posted: (() -> Unit)? = null
            f.lifecycle.finishExit(42, { it.run() }, stop = { f.events += "stop $it" }) {
                posted = { f.completeExit(hasRestore = false, hasListeners = hasListeners) }
            }

            f.lifecycle.destroyed = true
            checkNotNull(posted).invoke()

            assertFalse(f.lifecycle.exiting)
            assertTrue(f.lifecycle.isIdle)
            assertFalse(f.held)
            assertEquals(listOf("stop 42", "wake lock false"), f.events)
        }
    }

    @Test
    fun isIdleTracksActiveLifecycleTransitions() {
        val f = Fixture()
        assertTrue(f.lifecycle.isIdle)

        f.lifecycle.starting = true
        assertFalse(f.lifecycle.isIdle)
        f.lifecycle.starting = false
        assertTrue(f.lifecycle.isIdle)

        f.lifecycle.transitioning = true
        assertFalse(f.lifecycle.isIdle)
        f.lifecycle.transitioning = false
        assertTrue(f.lifecycle.isIdle)

        f.lifecycle.exiting = true
        assertFalse(f.lifecycle.isIdle)
        f.completeExit(hasRestore = false, hasListeners = false)
        assertTrue(f.lifecycle.isIdle)
    }

    @Test
    fun destroyedExitStopsOnlyAnOwnedHandleOffTheWorker() {
        val worker = shutdownWorker()
        for (handle in listOf(0L, 42L)) {
            val f = Fixture()
            f.lifecycle.exiting = true
            f.lifecycle.destroyed = true

            f.lifecycle.finishExit(handle, worker, stop = f::recordStop) {
                error("unexpected exit continuation")
            }

            assertFalse(f.lifecycle.exiting)
            assertFalse(f.held)
            assertEquals(listOf("wake lock false"), f.events)
            if (handle == 0L) assertTrue(f.stopped.isEmpty())
            else assertEquals(handle to "appine-stop", f.awaitStop())
        }
    }

    @Test
    fun liveExitPreservesPendingRestoreAndRestartsForReturningListeners() {
        for (hasRestore in listOf(false, true)) {
            for (hasListeners in listOf(false, true)) {
                val f = Fixture()
                f.lifecycle.exiting = true
                f.completeExit(hasRestore, hasListeners)
                assertFalse(f.lifecycle.exiting)
                val expected = mutableListOf("wake lock false")
                if (!hasRestore) expected += "clear tabs"
                expected += if (hasListeners) "start or import" else "stop self"
                assertEquals(expected, f.events)
            }
        }
    }

    @Test
    fun destroyedStartDisposesOnlyASuccessfulResultEvenWithPendingExit() {
        for (success in listOf(false, true)) {
            val f = Fixture()
            val kernel = StartedKernel(42, Closeable { f.events += "close browser" }, true, false, null)
            val result = if (success) Result.success(kernel) else Result.failure(IllegalStateException())
            f.lifecycle.starting = true
            f.lifecycle.exiting = true
            f.lifecycle.destroyed = true

            f.lifecycle.completeStart(
                result,
                shutdown = f::recordStop,
                started = { error("unexpected kernel publication") },
                failed = { error("unexpected failure report") },
                exit = { error("unexpected exit") },
            )

            assertFalse(f.lifecycle.starting)
            assertFalse(f.held)
            if (success) {
                assertEquals(listOf("wake lock false", "close browser"), f.events)
                assertEquals(42L to "appine-stop", f.awaitStop())
            } else {
                assertEquals(listOf("wake lock false"), f.events)
                assertTrue(f.stopped.isEmpty())
            }
        }
    }

    @Test
    fun wakeLockPolicyCoversEachReasonToStayAwakeAndDestructionOverridesAll() {
        val state = ServiceLifecycle {}
        fun checkPolicies(machine: Long, switching: Boolean, busy: Boolean, vararg livePolicies: RunPolicy) {
            for (destroyed in listOf(false, true)) {
                state.destroyed = destroyed
                for (policy in RunPolicy.entries) {
                    assertEquals(policy.name, !destroyed && policy in livePolicies,
                        state.wantsWakeLock(policy, machine, switching) { busy })
                }
            }
        }
        checkPolicies(0, false, true)
        checkPolicies(0, true, false, RunPolicy.BUSY)
        checkPolicies(42, false, false, RunPolicy.ALWAYS)
        checkPolicies(42, false, true, RunPolicy.ALWAYS, RunPolicy.BUSY)
        for (flag in listOf(state::starting, state::transitioning, state::booting, state::exiting)) {
            flag.set(true)
            checkPolicies(0, false, false, RunPolicy.ALWAYS, RunPolicy.BUSY)
            flag.set(false)
        }
        // Active backup holds wake lock under every RunPolicy (including SLEEP) until destroyed.
        for (destroyed in listOf(false, true)) {
            state.destroyed = destroyed
            for (policy in RunPolicy.entries) {
                assertEquals(
                    "backup under ${policy.name} (destroyed=$destroyed)",
                    !destroyed,
                    state.wantsWakeLock(policy, machine = 0, switching = false, backup = true) { false },
                )
            }
        }
    }

    @Test
    fun downloadProgressScalesLargeTotalsWithoutIntOverflow() {
        assertEquals(null, TerminalService.downloadProgress(done = 0L, total = 0L))
        assertEquals(null, TerminalService.downloadProgress(done = 50L, total = -1L))
        assertEquals(100 to 50, TerminalService.downloadProgress(done = 50L, total = 100L))
        assertEquals(100 to 0, TerminalService.downloadProgress(done = -10L, total = 100L))
        assertEquals(100 to 100, TerminalService.downloadProgress(done = 150L, total = 100L))
        assertEquals(
            Int.MAX_VALUE to Int.MAX_VALUE,
            TerminalService.downloadProgress(done = Int.MAX_VALUE.toLong(), total = Int.MAX_VALUE.toLong()),
        )

        val twoGiB = 2L * 1024L * 1024L * 1024L
        assertEquals(
            (twoGiB ushr 1).toInt() to (twoGiB ushr 2).toInt(),
            TerminalService.downloadProgress(done = twoGiB / 2, total = twoGiB),
        )

        val tenGiB = 10L * 1024L * 1024L * 1024L
        val (scaledMax, scaledCur) = checkNotNull(TerminalService.downloadProgress(done = tenGiB / 2, total = tenGiB))
        assertTrue("scaled max must be positive", scaledMax > 0)
        assertEquals(scaledMax / 2, scaledCur)

        assertEquals(
            Int.MAX_VALUE to Int.MAX_VALUE,
            TerminalService.downloadProgress(done = Long.MAX_VALUE, total = Long.MAX_VALUE),
        )
        assertEquals(
            Int.MAX_VALUE to 0,
            TerminalService.downloadProgress(done = 0L, total = Long.MAX_VALUE),
        )
    }

    @Test
    fun noticeQueuePreservesFifoOrderAndBoundsSize() {
        val queue = NoticeQueue(maxSize = 3)
        assertTrue(queue.isEmpty)
        assertEquals(null, queue.take())

        val first = TerminalService.Notice("Backup imported", toast = true)
        val second = TerminalService.Notice("Setup error", toast = false)
        queue.add(first)
        queue.add(second)
        assertFalse(queue.isEmpty)
        assertEquals(first, queue.take())
        assertEquals(second, queue.take())
        assertEquals(null, queue.take())
        assertTrue(queue.isEmpty)

        // Exceeding maxSize drops the oldest unconsumed notices while keeping the newest in FIFO order.
        val n1 = TerminalService.Notice("n1")
        val n2 = TerminalService.Notice("n2", toast = true)
        val n3 = TerminalService.Notice("n3")
        val n4 = TerminalService.Notice("n4", toast = true)
        queue.add(n1)
        queue.add(n2)
        queue.add(n3)
        queue.add(n4)
        assertEquals(n2, queue.take())
        assertEquals(n3, queue.take())
        assertEquals(n4, queue.take())
        assertEquals(null, queue.take())

        queue.add(n1)
        queue.clear()
        assertTrue(queue.isEmpty)
        assertEquals(null, queue.take())
    }
}
