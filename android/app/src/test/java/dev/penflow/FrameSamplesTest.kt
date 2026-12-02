package dev.penflow

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class FrameSamplesTest {
    /** What MediaCodec hands back for a frame queued with [ptsNs]. */
    private fun decoderOutputUs(ptsNs: Long) = ptsNs / 1000

    @Test
    fun everyDecodedFrameFindsItsSample() {
        val s = FrameSamples<Long>()
        // PC timestamps are encoder sample times: multiples of 100 ns, rarely
        // of 1000 ns. Before keying by microseconds, 9 in 10 were lost.
        val pts = (0 until 120).map { 8_333_300L * it + 1_234_500L }
        pts.forEach { s.put(it, it) }
        val found = pts.count { s.take(decoderOutputUs(it)) == it }
        assertEquals(pts.size, found)
        assertEquals(0, s.size)
    }

    @Test
    fun oldSamplesAreDropped() {
        val s = FrameSamples<String>(maxAgeUs = 1_000_000L)
        s.put(1_000_000_000L, "old")
        s.put(2_500_000_000L, "new")
        assertNull(s.take(decoderOutputUs(1_000_000_000L)))
        assertEquals("new", s.take(decoderOutputUs(2_500_000_000L)))
    }
}

class MediaCodecCapsTest {
    @Test
    fun softwareCodecsAreRecognisedByName() {
        org.junit.Assert.assertTrue(MediaCodecCaps.isSoftwareCodecName("OMX.google.h264.decoder"))
        org.junit.Assert.assertTrue(MediaCodecCaps.isSoftwareCodecName("c2.android.hevc.decoder"))
        org.junit.Assert.assertFalse(MediaCodecCaps.isSoftwareCodecName("c2.qti.avc.decoder"))
        org.junit.Assert.assertFalse(MediaCodecCaps.isSoftwareCodecName("OMX.qcom.video.decoder.hevc"))
    }
}
