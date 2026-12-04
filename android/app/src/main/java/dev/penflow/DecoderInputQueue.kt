package dev.penflow

/**
 * Coded frames waiting for a decoder input buffer.
 *
 * The decoder pulls frames as it frees input buffers. If it stops pulling
 * (a stalled or failed codec), the queue used to grow without bound. And
 * once any frame is dropped, every later frame until the next keyframe
 * references a picture the decoder never saw, which shows as smeared
 * garbage until the stream happens to send a keyframe.
 *
 * So: at most [maxFrames] wait here (3: every frame waiting here is a
 * frame of latency). On overflow the queue is cleared and
 * the stream "needs a keyframe": non-key frames are dropped until one
 * arrives, and the caller is told to ask the PC for one (MSG_REQUEST_IDR).
 * [needKeyframe] does the same for a frame lost elsewhere (one too big
 * for the decoder's input buffer).
 */
class DecoderInputQueue(private val maxFrames: Int = 3) {

    class Frame(val ptsNs: Long, val data: ByteArray, val isKeyframe: Boolean)

    enum class Offer {
        /** Queued. */
        QUEUED,
        /** Dropped: waiting for a keyframe that was already requested. */
        DROPPED,
        /** Dropped, and the caller must request a keyframe from the PC. */
        DROPPED_REQUEST_KEYFRAME,
    }

    private val frames = ArrayDeque<Frame>()
    private var waitingForKeyframe = false

    val size: Int get() = frames.size

    fun offer(frame: Frame): Offer {
        if (waitingForKeyframe) {
            if (!frame.isKeyframe) return Offer.DROPPED
            waitingForKeyframe = false
        }
        if (frames.size >= maxFrames) {
            frames.clear()
            if (frame.isKeyframe) {
                // The keyframe itself restarts the stream.
                frames.addLast(frame)
                return Offer.QUEUED
            }
            waitingForKeyframe = true
            return Offer.DROPPED_REQUEST_KEYFRAME
        }
        frames.addLast(frame)
        return Offer.QUEUED
    }

    fun poll(): Frame? = frames.removeFirstOrNull()

    /**
     * A frame was lost after leaving the queue. Drop what's queued (it
     * references the lost frame) and wait for a keyframe. Returns true
     * if the caller should request one (false if already waiting).
     */
    fun needKeyframe(): Boolean {
        frames.clear()
        if (waitingForKeyframe) return false
        waitingForKeyframe = true
        return true
    }
}
