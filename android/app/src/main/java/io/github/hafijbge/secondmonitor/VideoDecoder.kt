package io.github.hafijbge.secondmonitor

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * How long the network thread may block on a full decoder queue. Forty
 * milliseconds is two frames at 60 fps: long enough to ride out a scheduling
 * hiccup, short enough that it can never turn into visible delay.
 */
private const val BACKLOG_WAIT_MS = 40L

/** Result of feeding one access unit to the decoder. */
enum class DecodeResult {
    /** Handed to the codec thread. */
    QUEUED,

    /** The pipeline is behind and this unit was refused (watchdog territory). */
    BUSY,

    /**
     * Deliberately dropped along with every following non-IDR frame. The only
     * legal way to skip work in a predictive codec: an IDR is self-contained,
     * a missing P frame is a reference the decoder will never have.
     */
    DROPPED,
}

/**
 * Hardware H.264 decoder rendering straight to a Surface.
 *
 * MediaCodec is not thread-safe, yet frames arrive from two threads (TCP
 * fallback and UDP). All codec calls therefore happen on one internal
 * "codec-loop" thread; [decode] only hands access units to a bounded queue.
 * Some vendor decoders (notably MediaTek's) also wedge at runtime when
 * configured with low-latency keys - configure() succeeds, the codec eats a
 * few frames, then accepts no input and emits no output forever. [variant]
 * controls those keys; a wedged decoder is rebuilt with [VARIANT_PLAIN].
 */
class VideoDecoder(
    codecName: String?,
    surface: Surface,
    width: Int,
    height: Int,
    sps: ByteArray?,
    pps: ByteArray?,
    variant: Int = VARIANT_LOW_LATENCY,
    /**
     * MediaFormat MIME of the stream: AVC, HEVC or AV1. The host picks the
     * actual codec in its server hello; this must match it or the decoder
     * rejects every frame. Defaults to AVC for the classic H.264 path.
     */
    val mimeType: String = MediaFormat.MIMETYPE_VIDEO_AVC,
) {
    private val codec: MediaCodec = codecName?.let { MediaCodec.createByCodecName(it) }
        ?: MediaCodec.createDecoderByType(mimeType)
    @Volatile private var running = true
    /** First failure on the codec thread; decode() rethrows it to trigger a rebuild. */
    @Volatile private var failure: Exception? = null
    /**
     * Short queue: latency beats completeness. Four access units is already
     * ~65 ms of buffer at 60 fps and anything deeper only adds delay.
     *
     * v0.3.11: a full queue no longer means "drop this one". TCP gives the
     * sender back-pressure, so a short wait costs nothing; dropping a P frame
     * is never free, because it removes a reference and the picture stays
     * broken until the next IDR. When the backlog is real the whole queue is
     * flushed and only an IDR is accepted - the one thing a decoder can always
     * start from.
     */
    private val feed = ArrayBlockingQueue<AccessUnit>(4)
    /** Set when the queue was flushed: only an IDR may enter now. */
    private var awaitingIdr = false
    /** Frames dropped while waiting for the IDR that ends [awaitingIdr]. */
    private var idrWaits = 0
    /** Backlog flushes, for the rate-limited log line. */
    private var backlogDrops = 0
    private val codecThread: Thread
    /** Frames queued into the codec (drained from [feed] on the codec thread). */
    @Volatile var fed: Int = 0
        private set
    /**
     * Access units the network side handed over (they made it into [feed]).
     * This is the honest "the stream is alive" counter for the watchdog:
     * [fed] stops growing when the codec stops consuming, which is exactly
     * how a wedged MediaTek decoder looks - frames keep arriving, the codec
     * takes none, and a `fed`-based watchdog mistakes it for a starving
     * stream and waits forever.
     */
    @Volatile var offered: Int = 0
        private set
    @Volatile var rendered: Int = 0
        private set
    private var lastOutputAt = SystemClock.elapsedRealtime()
    private var stallLogged = false
    private var wedgeLogged = false

    private class AccessUnit(val data: ByteArray, val ptsUs: Long)

    init {
        val format = MediaFormat.createVideoFormat(mimeType, width, height).apply {
            // Codec-specific data is codec-specific:
            //  * H.264: csd-0 = SPS, csd-1 = PPS (both with start codes).
            //  * HEVC:  csd-0 = VPS+SPS+PPS concatenated (start codes).
            //  * AV1:   no separate parameter sets - the sequence header travels
            //           in-band in every key frame (NVENC repeatSeqHdr=1), and
            //           the decoder reads it from the bitstream. Passing an
            //           H.264 SPS/PPS here (or none under the wrong key) makes
            //           configure() succeed but every frame fail to decode.
            when {
                mimeType == MediaFormat.MIMETYPE_VIDEO_AV1 && sps != null -> {
                    // AV1 csd-0 is the Sequence Header OBU (not SPS/PPS). We
                    // extracted it from a key frame and pass it verbatim, with
                    // its LEB128 size field, as a low-overhead OBU. The same
                    // OBU also repeats in-band (NVENC repeatSeqHdr=1), so a
                    // decoder that ignores csd still works.
                    setByteBuffer("csd-0", ByteBuffer.wrap(sps))
                }
                mimeType == MediaFormat.MIMETYPE_VIDEO_AV1 -> {
                    // No sequence header captured yet: rely on in-band.
                }
                mimeType == MediaFormat.MIMETYPE_VIDEO_HEVC && sps != null -> {
                    // For HEVC the caller packs VPS+SPS+PPS into `sps`.
                    setByteBuffer("csd-0", ByteBuffer.wrap(sps))
                }
                sps != null && pps != null -> {
                    setByteBuffer("csd-0", ByteBuffer.wrap(sps))
                    setByteBuffer("csd-1", ByteBuffer.wrap(pps))
                }
            }
            setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, width * height)
            // Rung 2 = both keys (lowest latency), rung 1 = low-latency
            // output only. Some MediaTek decoders wedge permanently when the
            // codec thread is pinned to realtime priority, so priority is the
            // first thing the fallback ladder drops.
            if (variant >= VARIANT_LOW_LATENCY_ONLY) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                    setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                }
            }
            if (variant >= VARIANT_LOW_LATENCY) {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                    setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
                }
            }
        }
        try {
            codec.configure(format, surface, null, 0)
            codec.start()
        } catch (e: Exception) {
            // Some AV1 decoders reject a raw Sequence Header OBU in csd-0 and
            // only accept the in-band one. Retry once without any csd before
            // giving up - the bitstream carries the sequence header anyway.
            if (mimeType == MediaFormat.MIMETYPE_VIDEO_AV1 && sps != null) {
                try {
                    format.removeKey("csd-0")
                    codec.configure(format, surface, null, 0)
                    codec.start()
                    DiagLog.i(TAG, "AV1 decoder needed no csd; retried in-band")
                } catch (e2: Exception) {
                    codec.release()
                    throw IllegalStateException("AV1 decoder rejected ${width}x$height (with and without csd): ${e2.message}", e2)
                }
            } else {
                codec.release()
                throw IllegalStateException("video decoder rejected ${width}x$height: ${e.message}", e)
            }
        }
        DiagLog.i(
            TAG,
            "codec loop up: $width x $height, variant $variant " +
                when (variant) {
                    VARIANT_LOW_LATENCY -> "(low-latency + realtime)"
                    VARIANT_LOW_LATENCY_ONLY -> "(low-latency only)"
                    else -> "(plain)"
                },
        )
        val t = thread(name = "codec-loop") { loop() }
        codecThread = t
    }

    /**
     * Queues one access unit.
     *
     * The invariant that keeps the picture intact: what reaches the codec is
     * always a legal subsequence of the bitstream. Skipping work is only
     * legal if everything up to the next IDR is skipped with it.
     */
    fun decode(data: ByteArray, ptsUs: Long): DecodeResult {
        failure?.let { throw it }
        if (!running) throw IllegalStateException("decoder stopped")
        if (awaitingIdr) {
            // Between a flush and the next IDR every P frame is unplayable: it
            // references a picture this decoder never received. Feeding it
            // anyway is exactly the mosaic we are trying to get rid of.
            if (!isIdr(data)) {
                // v0.3.15: this used to be silent, which made a stream stuck
                // here indistinguishable from one that never arrived at all -
                // both show "0 frames queued". Counting it separates the two.
                idrWaits++
                if (idrWaits == 1 || idrWaits % 120 == 0) {
                    DiagLog.w(TAG, "waiting for the next IDR ($idrWaits frames dropped since the flush)")
                }
                return DecodeResult.DROPPED
            }
            feed.clear()
            awaitingIdr = false
            idrWaits = 0
        }
        val au = AccessUnit(data, ptsUs)
        if (feed.offer(au)) {
            offered++
            return DecodeResult.QUEUED
        }
        // Full. The caller is the TCP reader and refusing to read is what makes
        // the host slow down - much better than throwing frames away.
        if (feed.offer(au, BACKLOG_WAIT_MS, TimeUnit.MILLISECONDS)) {
            offered++
            return DecodeResult.QUEUED
        }
        feed.clear()
        awaitingIdr = true
        backlogDrops++
        if (backlogDrops == 1 || backlogDrops % 30 == 0) {
            DiagLog.w(TAG, "decoder backlog, restarting at the next IDR ($backlogDrops flushes)")
        }
        return DecodeResult.DROPPED
    }

    /**
     * True when this access unit is a random-access point the decoder can
     * start from after a flush. Codec-specific:
     *  * H.264: an IDR slice is NAL type 5.
     *  * HEVC:  IDR_W_RADL (19) / IDR_N_LP (20) / CRA (21), from the 2-byte
     *           NAL header ((byte0 >> 1) & 0x3f).
     *  * AV1:   a key frame. We detect either a Sequence Header OBU (type 1,
     *           emitted on every key frame with repeatSeqHdr) or a frame OBU
     *           (type 6 / type 3) whose frame_type bit says KEY (0).
     */
    private fun isIdr(data: ByteArray): Boolean {
        val head = if (data.size > 4096) data.copyOfRange(0, 4096) else data
        return when (mimeType) {
            MediaFormat.MIMETYPE_VIDEO_HEVC -> {
                nalUnits(head).any { nal ->
                    if (nal.isEmpty()) false
                    else {
                        val t = (nal[0].toInt() and 0x7f) shr 1
                        t == 19 || t == 20 || t == 21
                    }
                }
            }
            MediaFormat.MIMETYPE_VIDEO_AV1 -> isAv1KeyFrame(head)
            else -> nalUnits(head).any { it.isNotEmpty() && (it[0].toInt() and 0x1f) == 5 }
        }
    }

    /** When the decoder last rendered to the surface (elapsedRealtime). */
    fun lastRenderedAt(): Long = lastOutputAt

    /** One thread owns the codec end to end: drain output, then feed input. */
    private fun loop() {
        val info = MediaCodec.BufferInfo()
        // Held between loop iterations until an input buffer frees up, so a
        // full input pipeline never loses or reorders an access unit.
        var pending: AccessUnit? = null
        var basePts = -1L
        var lastPts = -1L
        try {
            while (running) {
                drainOutput(info)
                if (pending == null) {
                    pending = if (running) feed.poll(10, TimeUnit.MILLISECONDS) else null
                }
                val au = pending
                if (au == null) continue
                val index = codec.dequeueInputBuffer(0)
                if (index < 0) {
                    // Codec pipeline full. Without a pause this becomes a hot
                    // spin on one core - 100% CPU, battery, and enough
                    // contention to starve the network threads feeding us.
                    Thread.sleep(2)
                    continue
                }
                pending = null
                val buffer = codec.getInputBuffer(index)
                if (buffer == null || au.data.size > buffer.capacity()) {
                    throw IllegalStateException(
                        "access unit ${au.data.size}B exceeds input buffer ${buffer?.capacity() ?: -1}B",
                    )
                }
                buffer.clear()
                buffer.put(au.data)
                // Some decoders choke on huge or non-monotonic timestamps
                // (UDP PTS comes from nanoTime, TCP PTS from the PC): hand
                // out small, strictly increasing presentation times instead.
                if (basePts < 0) basePts = au.ptsUs
                var pts = au.ptsUs - basePts
                if (pts <= lastPts) pts = lastPts + 1000
                lastPts = pts
                codec.queueInputBuffer(index, 0, au.data.size, pts, 0)
                fed++
                if (fed % 500 == 0) DiagLog.i(TAG, "decoder fed $fed frames, rendered $rendered")
            }
        } catch (e: Exception) {
            if (running) {
                failure = e
                DiagLog.w(TAG, "codec loop failed", e)
            }
        }
    }

    private fun drainOutput(info: MediaCodec.BufferInfo) {
        while (running) {
            val index = try {
                codec.dequeueOutputBuffer(info, 0)
            } catch (e: IllegalStateException) {
                throw e
            }
            when {
                index >= 0 -> {
                    // Render immediately: lowest latency, no A/V sync needed.
                    codec.releaseOutputBuffer(index, true)
                    rendered++
                    lastOutputAt = SystemClock.elapsedRealtime()
                    stallLogged = false
                    if (rendered == 1 || rendered % 100 == 0) {
                        DiagLog.i(TAG, "decoder rendered $rendered frames")
                    }
                }
                index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> {
                    DiagLog.i(TAG, "decoder format changed: $info")
                }
                else -> {
                    val now = SystemClock.elapsedRealtime()
                    if (now - lastOutputAt > 3000 && !stallLogged) {
                        DiagLog.w(TAG, "no decoder output for 3s (media codec may be starved or broken)")
                        stallLogged = true
                    }
                    // The wedge signature: the codec eats frames but never
                    // draws. Say so once, loudly, for the diagnostics export.
                    if (fed >= 10 && rendered <= 1 && now - lastOutputAt > 5000 && !wedgeLogged) {
                        DiagLog.w(TAG, "decoder wedged? fed $fed frames but rendered $rendered (vendor decoder may dislike its config keys)")
                        wedgeLogged = true
                    }
                    break
                }
            }
        }
    }

    fun release() {
        running = false
        runCatching { feed.clear() }
        // The codec thread uses non-blocking dequeues, so it exits within
        // milliseconds; joining first keeps stop() free of the "pending
        // dequeue request cancelled" race.
        runCatching { codecThread.join(1000) }
        // v0.3.15: stop()/release() are unbounded and a wedged vendor codec
        // can block in them forever. This method runs while the caller holds
        // decoderLock, so blocking here freezes the socket reader with it -
        // the host then times out its own write and the session dies with
        // nothing useful in the log. Tear the codec down on a side thread and
        // give up on it rather than the stream: leaking one codec instance is
        // recoverable, a permanently frozen session is not.
        val teardown = thread(name = "codec-teardown") {
            runCatching { codec.stop() }.onFailure { DiagLog.w(TAG, "stop", it) }
            runCatching { codec.release() }
        }
        teardown.join(1_500)
        if (teardown.isAlive) {
            DiagLog.w(TAG, "codec teardown is stuck; abandoning it rather than blocking the stream")
        }
    }

    companion object {
        private const val TAG = "VideoDecoder"

        /** Plain configuration: no low-latency or priority keys. */
        const val VARIANT_PLAIN = 0

        /** KEY_LOW_LATENCY (Android 11+) but default thread priority. */
        const val VARIANT_LOW_LATENCY_ONLY = 1

        /** KEY_LOW_LATENCY plus realtime priority: lowest latency, default. */
        const val VARIANT_LOW_LATENCY = 2

        /** Splits an Annex B buffer into NAL units (without start codes). */
        fun nalUnits(data: ByteArray): List<ByteArray> {
            val starts = mutableListOf<Int>() // index of first byte after each start code
            var i = 0
            while (i + 2 < data.size) {
                if (data[i].toInt() == 0 && data[i + 1].toInt() == 0 && data[i + 2].toInt() == 1) {
                    starts.add(i + 3)
                    i += 3
                } else {
                    i++
                }
            }
            return starts.mapIndexed { n, start ->
                var end = if (n + 1 < starts.size) starts[n + 1] - 3 else data.size
                // A 4-byte start code leaves a trailing zero on the previous NAL.
                while (end > start && n + 1 < starts.size && data[end - 1].toInt() == 0) end--
                data.copyOfRange(start, end)
            }
        }

        fun withStartCode(nal: ByteArray): ByteArray = byteArrayOf(0, 0, 0, 1) + nal

        /**
         * Extracts the first Sequence Header OBU (type 1) from an AV1
         * low-overhead / length-prefixed OBU stream, returned verbatim with its
         * header and LEB128 size field — the form MediaCodec expects in csd-0.
         * Returns null when no sequence header is present (a non-key frame).
         */
        fun av1SequenceHeader(data: ByteArray): ByteArray? {
            var i = 0
            while (i < data.size) {
                val obuStart = i
                val h = data[i].toInt() and 0xff
                i++
                val type = (h shr 3) and 0x0f
                val hasExt = (h and 0x04) != 0
                val hasSize = (h and 0x02) != 0
                if (hasExt) {
                    if (i >= data.size) return null
                    i++
                }
                var size = 0
                if (hasSize) {
                    var shift = 0
                    while (i < data.size && shift < 28) {
                        val b = data[i].toInt() and 0xff
                        i++
                        size = size or ((b and 0x7f) shl shift)
                        if ((b and 0x80) == 0) break
                        shift += 7
                    }
                } else {
                    size = data.size - i
                }
                if (size <= 0 || i + size > data.size) return null
                if (type == 1) return data.copyOfRange(obuStart, i + size)
                i += size
            }
            return null
        }

        /**
         * True when [data] (AV1 low-overhead / length-prefixed OBU stream)
         * carries a key frame. NVENC is configured with outputAnnexBFormat=0,
         * so OBUs are, per byte: header(1) [extension(1)] size(leb128) payload.
         * OBU type is (header >> 3) & 0x0f. A key frame is signalled either by
         * OBU_SEQUENCE_HEADER (type 1, emitted on every key frame with
         * repeatSeqHdr) or by a frame OBU (FRAME=6 / FRAME_HEADER=3) whose
         * first payload bit, frame_type, is 0 (KEY_FRAME).
         */
        fun isAv1KeyFrame(data: ByteArray): Boolean {
            var i = 0
            var seqHeader = false
            while (i < data.size) {
                val h = data[i].toInt() and 0xff
                i++
                val type = (h shr 3) and 0x0f
                val hasExt = (h and 0x04) != 0
                val hasSize = (h and 0x02) != 0
                if (hasExt) {
                    if (i >= data.size) break
                    i++ // skip extension byte
                }
                if (hasSize) {
                    // Skip the LEB128 size field.
                    var shift = 0
                    var size = 0
                    while (i < data.size && shift < 28) {
                        val b = data[i].toInt() and 0xff
                        i++
                        size = size or ((b and 0x7f) shl shift)
                        if ((b and 0x80) == 0) break
                        shift += 7
                    }
                    if (size <= 0 || i >= data.size) continue
                    when (type) {
                        1 -> seqHeader = true // OBU_SEQUENCE_HEADER
                        6, 3 -> {
                            // payload[0]: frame_type is bit 7 (0 = key frame)
                            val first = data[i].toInt() and 0xff
                            if ((first and 0x80) == 0) return true
                        }
                    }
                    i += size
                } else {
                    // OBU without size field: can't reliably walk further.
                    break
                }
            }
            return seqHeader
        }

        /**
         * True when [data] carries an HEVC VPS/SPS/PPS set (types 32/33/34),
         * read from the 2-byte NAL header: type = (byte0 >> 1) & 0x3f.
         */
        fun hasHevcParams(data: ByteArray): Boolean {
            return nalUnits(data).any { nal ->
                if (nal.isEmpty()) false
                else {
                    val t = (nal[0].toInt() and 0x7f) shr 1
                    t == 32 || t == 33 || t == 34
                }
            }
        }
    }
}
