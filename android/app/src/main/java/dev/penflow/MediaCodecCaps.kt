package dev.penflow

import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.os.Build
import android.util.Log

/**
 * Queries [MediaCodecList] for hardware-accelerated video decoders.
 *
 * Result is the bitmask reported in HELLO_ANDROID.codec_caps:
 *   bit 0 = H.264, bit 1 = HEVC, bit 2 = AV1
 *
 * Software-only decoders are excluded — for low-latency display we want hardware paths.
 */
object MediaCodecCaps {

    private const val TAG = "MediaCodecCaps"

    fun queryHardwareDecodeBitmask(): Int {
        var caps = 0
        val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
        for (info in list.codecInfos) {
            if (info.isEncoder) continue
            if (!isHardware(info.name, info)) continue
            for (mime in info.supportedTypes) {
                when (mime.lowercase()) {
                    "video/avc"  -> caps = caps or Protocol.CODEC_CAPS_H264
                    "video/hevc" -> caps = caps or Protocol.CODEC_CAPS_HEVC
                    "video/av01" -> caps = caps or Protocol.CODEC_CAPS_AV1
                }
            }
        }
        Log.i(TAG, "hardware decode caps: 0x${"%02x".format(caps)} " +
            "(H264=${caps and Protocol.CODEC_CAPS_H264 != 0}, " +
            "HEVC=${caps and Protocol.CODEC_CAPS_HEVC != 0}, " +
            "AV1=${caps and Protocol.CODEC_CAPS_AV1 != 0})")
        return caps
    }

    /** `isHardwareAccelerated` exists from Android 10 (API 29); minSdk is
     *  28, where calling it crashes with NoSuchMethodError at launch. On
     *  Android 9 go by the name: the platform's software codecs are
     *  `OMX.google.*` (and `c2.android.*` on later builds). */
    private fun isHardware(name: String, info: MediaCodecInfo): Boolean =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) info.isHardwareAccelerated
        else !isSoftwareCodecName(name)

    fun isSoftwareCodecName(name: String): Boolean {
        val n = name.lowercase()
        return n.startsWith("omx.google.") || n.startsWith("c2.android.")
    }
}
