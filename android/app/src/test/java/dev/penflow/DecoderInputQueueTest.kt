package dev.penflow

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DecoderInputQueueTest {
    private fun f(pts: Long, key: Boolean = false) =
        DecoderInputQueue.Frame(pts, ByteArray(4), key)

    @Test
    fun framesComeOutInOrder() {
        val q = DecoderInputQueue(maxFrames = 4)
        for (i in 1L..3L) assertEquals(DecoderInputQueue.Offer.QUEUED, q.offer(f(i)))
        assertEquals(1L, q.poll()!!.ptsNs)
        assertEquals(2L, q.poll()!!.ptsNs)
        assertEquals(3L, q.poll()!!.ptsNs)
        assertNull(q.poll())
    }

    @Test
    fun overflowClearsAndWaitsForAKeyframe() {
        val q = DecoderInputQueue(maxFrames = 3)
        for (i in 1L..3L) q.offer(f(i))
        // A stalled decoder: the 4th frame overflows.
        assertEquals(DecoderInputQueue.Offer.DROPPED_REQUEST_KEYFRAME, q.offer(f(4)))
        assertEquals(0, q.size)
        // Only one request; later non-key frames are just dropped.
        assertEquals(DecoderInputQueue.Offer.DROPPED, q.offer(f(5)))
        assertEquals(DecoderInputQueue.Offer.DROPPED, q.offer(f(6)))
        // The requested keyframe restarts the stream.
        assertEquals(DecoderInputQueue.Offer.QUEUED, q.offer(f(7, key = true)))
        assertEquals(DecoderInputQueue.Offer.QUEUED, q.offer(f(8)))
        assertEquals(7L, q.poll()!!.ptsNs)
        assertEquals(8L, q.poll()!!.ptsNs)
    }

    @Test
    fun aKeyframeThatOverflowsReplacesTheBacklog() {
        val q = DecoderInputQueue(maxFrames = 2)
        q.offer(f(1)); q.offer(f(2))
        assertEquals(DecoderInputQueue.Offer.QUEUED, q.offer(f(3, key = true)))
        assertEquals(3L, q.poll()!!.ptsNs)
        assertNull(q.poll())
    }

    @Test
    fun aFrameLostLaterAlsoWaitsForAKeyframe() {
        val q = DecoderInputQueue()
        q.offer(f(1)); q.offer(f(2))
        assertTrue(q.needKeyframe())
        assertFalse("already requested", q.needKeyframe())
        assertEquals(0, q.size)
        assertEquals(DecoderInputQueue.Offer.DROPPED, q.offer(f(3)))
        assertEquals(DecoderInputQueue.Offer.QUEUED, q.offer(f(4, key = true)))
    }

    @Test
    fun memoryStaysBoundedWhileTheDecoderIsStuck() {
        val q = DecoderInputQueue(maxFrames = 8)
        for (i in 1L..10_000L) q.offer(f(i, key = i % 600 == 0L))
        assertTrue(q.size <= 8)
    }
}
