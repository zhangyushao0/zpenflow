package dev.penflow

import java.util.concurrent.ConcurrentHashMap

/**
 * HUD samples waiting for their frame to come out of the decoder.
 *
 * Keyed by the frame's presentation time in **microseconds**: that is what
 * MediaCodec carries through (`queueInputBuffer(..., ptsNs / 1000, ...)` in,
 * `BufferInfo.presentationTimeUs` out). The PC's `pts_ns` is the encoder's
 * sample time, a multiple of 100 ns, so keying by nanoseconds and looking up
 * `presentationTimeUs * 1000` matched only one frame in ten and the HUD
 * lost most of its samples.
 */
class FrameSamples<T>(private val maxAgeUs: Long = 1_000_000L) {
    private val pending = ConcurrentHashMap<Long, T>()

    /** Record the sample for the frame with PC timestamp [ptsNs]; drops
     *  samples older than [maxAgeUs] so the map stays bounded if the decoder
     *  never returns some frames. */
    fun put(ptsNs: Long, sample: T) {
        val us = ptsNs / 1000
        pending[us] = sample
        val cutoff = us - maxAgeUs
        pending.keys.removeAll { it < cutoff }
    }

    /** The sample for the decoded frame with [presentationTimeUs], if any. */
    fun take(presentationTimeUs: Long): T? = pending.remove(presentationTimeUs)

    val size: Int get() = pending.size
}
