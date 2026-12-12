package io.github.hafijbge.secondmonitor

import android.graphics.Bitmap
import android.media.MediaFormat
import android.os.Build
import android.os.SystemClock
import android.view.Surface
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.EOFException
import java.io.IOException
import java.io.InputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Socket
import java.net.SocketTimeoutException
import java.nio.ByteBuffer
import java.util.concurrent.CompletableFuture
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket
import kotlin.concurrent.thread

/** What the client asks the host for. */
data class StreamRequest(
    val width: Int,
    val height: Int,
    val dpi: Int,
    val fps: Int,
    val bitrateKbps: Int,
    val clipboard: Boolean,
    val decoderName: String?,
    /** VideoDecoder config variant that worked on this device last time. */
    val decoderVariant: Int = VideoDecoder.VARIANT_LOW_LATENCY,
    /** Which monitor to show: SCREEN_PRIMARY / SECONDARY / AUTO (v0.6.0). */
    val screen: Int = Protocol.SCREEN_AUTO,
    /** 指针由本机绘制（v0.7.4）：主机不再烘焙，走 MSG_CURSOR 通道。 */
    val localPointer: Boolean = false,
)

/** Pointer image with its hotspot, in host pixels. */
class CursorImage(val bitmap: Bitmap, val hotX: Int, val hotY: Int)

/**
 * Connects to the host, decodes the video onto [surface], and carries input,
 * clipboard and files both ways. Callbacks run on background threads.
 */
class StreamClient(
    private val host: String,
    private val port: Int,
    private val surface: Surface,
    private val request: StreamRequest,
    private val files: FileStore,
    private val trust: TrustStore,
    private val listener: Listener,
    /** IP [host] resolved to last time: dialled first, DNS only on failure. */
    private val hintAddress: String = "",
    /**
     * Addresses to try, in order (v0.5.7): IPv4, IPv6, then the domain the
     * user typed. Every one of them belongs to the same PC, so a stale address
     * costs one timeout instead of a failed connection. Empty keeps the old
     * behaviour (hint, then every A/AAAA record).
     */
    private val plan: List<HostAddress> = emptyList(),
) {
    interface Listener {
        /**
         * First connection to this PC over WiFi: show [code] and ask the user
         * whether the PC shows the same one. Call [answer] with the result.
         */
        fun onVerifyPc(code: String, answer: (Boolean) -> Unit)
        /** The PC is asking its user to allow this tablet. */
        fun onWaitingForApproval(code: String)
        fun onConnected()
        /**
         * The PC reported its own name and the addresses it answers on
         * (v0.5.6, MSG_HOST_ADDRS). Arrives right after the session comes up;
         * a fresh report also means an address changed, so the saved list is
         * updated rather than accumulated.
         */
        fun onHostAddrs(name: String, addresses: List<Pair<Int, String>>)
        fun onVideoSize(width: Int, height: Int)
        fun onFirstFrame()
        /**
         * Pointer drawn by the app. [x]/[y] are fractions of the video, and
         * they run past 0..1 while the pointer is on a neighbouring screen.
         * [image] only when it changed. [dragging] means a window drag is
         * running on the host, so the frame already contains a cursor
         * (v0.3.32). [shape] is a standard Windows cursor id to draw as
         * vectors, 0 when the host sent pixels instead (v0.3.34). [away] is 0
         * while the pointer is on this screen, else the side it left through
         * (1 left, 2 right, 3 up, 4 down) - v0.8.0.
         */
        fun onCursor(
            visible: Boolean,
            dragging: Boolean,
            x: Float,
            y: Float,
            sourceWidth: Int,
            shape: Int,
            image: CursorImage?,
            away: Int = 0,
        )
        fun onClipboard(text: String)
        fun onTransfer(transfer: Transfer)
        fun onStats(fps: Float, mbps: Float, queueMs: Int, hostSendMs: Int)
        /** A decoder config has proven itself on this device; remember it. */
        fun onDecoderConfig(codecName: String?, variant: Int)
        /** Handshake settled: host chose codecMime (video/avc, video/hevc, video/av1)
         *  and we picked decoderName to play it. Published the instant we read
         *  the server hello 鈥?before any frame flows 鈥?so the UI can show
         *  which path was negotiated. */
        fun onCodecNegotiated(codecMime: String, decoderName: String?)
        fun onClosed(error: String?)
    }

    @Volatile private var closed = false
    /**
     * The PC ended this session on purpose (MSG_BYE, v0.3.37). The activity
     * checks it in `onClosed`: a goodbye must not be "recovered" by
     * auto-reconnect, or the PC's 断开连接 button looks broken.
     */
    @Volatile var hostSaidBye = false
        private set
    /** A new viewer took over this session (v0.6.5). */
    @Volatile var hostTakenOver = false
        private set
    private var socket: Socket? = null
    /**
     * Address the host name resolved to on the last successful connect
     * (v0.3.18). Only for display in the saved-hosts list: a domain that
     * quietly points at a different machine becomes visible there.
     */
    @Volatile var resolvedAddress: String = ""
    /** 实际拨通的端口：域名入口可能带自己的非常规端口。 */
    @Volatile var resolvedPort: Int = 0
        private set

    /** sha256 of the PC's certificate: the machine's identity (v0.5.7). */
    @Volatile var peerFingerprint: String = ""
        private set
    /** The PC's own name, from MSG_HOST_ADDRS; empty until it arrives. */
    @Volatile var remoteName: String = ""
        private set
    /** Addresses the PC says it answers on, as (family, text). */
    @Volatile var remoteAddrs: List<Pair<Int, String>> = emptyList()
        private set
    /** Each address dialled this session, in order, with the outcome. */
    val attempts: MutableList<Pair<String, Boolean>> =
        java.util.Collections.synchronizedList(ArrayList<Pair<String, Boolean>>())
    @Volatile private var output: DataOutputStream? = null
    /** UDP channel for mouse/touch input; null = input stays on TLS/TCP. */
    @Volatile private var udpSocket: DatagramSocket? = null
    /** Where the input socket points, kept so it can be rebuilt after a failure. */
    @Volatile private var udpTarget: InetSocketAddress? = null
    /**
     * When to retry the input socket, on the `System.nanoTime()` clock. 0 means
     * nothing is pending: either UDP never worked or it is working. A single
     * failed send used to disable UDP for the rest of the session, so one burst
     * of WiFi loss made every move pay the TCP queue (v0.3.23).
     */
    @Volatile private var udpRetryAt = 0L
    /** UDP channel receiving video; null = video stays on TLS/TCP. */
    @Volatile private var videoUdpSocket: DatagramSocket? = null
    /** True when video arrives over UDP only (no TCP video fallback). */
    @Volatile private var videoOverUdp = false

    /** Timestamp of the last keyframe request; requestKeyframe() throttles on it. */
    @Volatile private var lastKeyframeReq = 0L
    private val sender = Executors.newSingleThreadExecutor()
    // Volatile so the watchdogs can read it WITHOUT the lock. They must: the
    // lock is held across decoder construction and teardown, and a watchdog
    // that queues behind a wedged teardown is a watchdog that cannot report
    // the very stall it exists to catch (v0.3.15).
    @Volatile private var decoder: VideoDecoder? = null
    private val decoderLock = Any()
    /// Last time a video frame arrived from the PC, whatever route it took.
    /// The watchdog tells a dead stream (nothing arrives: nudge the encoder)
    /// apart from a wedged decoder (frames arrive, nothing is drawn).
    @Volatile private var lastVideoArrivalAt = SystemClock.elapsedRealtime()
    /// Consecutive frames dropped because the decoder pipeline was full; a
    /// long run of them means the codec stopped consuming and a keyframe is
    /// the quickest way back to a clean picture.
    @Volatile private var busyStreak = 0
    /// Decoder config variant in use; a wedged vendor decoder gets rebuilt
    /// once without the low-latency keys (see VideoDecoder).
    @Volatile private var decoderVariant = request.decoderVariant
    /// Codec in use; a decoder that wedges even in plain config gets replaced
    /// by the next one on the device (hardware first, software last).
    @Volatile private var decoderName = request.decoderName
    /**
     * MIME of the stream the host actually picked (AVC / HEVC / AV1). Set from
     * the server hello codec byte; the decoder is rebuilt to match it.
     */
    @Volatile private var streamMime = MediaFormat.MIMETYPE_VIDEO_AVC
    /// Variant already reported as working; [listener.onDecoderVariant] saves
    /// it so the next connection starts there.
    @Volatile private var variantReported = -1
    /// Access units skipped because the decoder pipeline was backed up.
    @Volatile private var busyFrames = 0
    /// Frames delivered by either route since the connection started; the
    /// rate controller compares it with what the decoder actually drew.
    @Volatile private var arrivedFrames = 0
    /// Frame loss over the last second, in per-mille. The rate controller
    /// needs a short window: a 5 s average reacts three steps too late on a
    /// link that saturates in the first 300 ms of a keyframe.
    @Volatile private var lossPermille = 0
    /// Frame rate the viewer asks for: the user's choice, or 60 for "auto".
    private val wantFps = if (request.fps in 5..120) request.fps else 60
    /**
     * Highest bitrate the controller may ask for at a given frame rate.
     * "Auto" means ~0.15 bit per pixel: desktop text needs the headroom, and
     * the controller drops back as soon as the link complains. A user-picked
     * number is a hard ceiling.
     *
     * v0.3.14: computed from the size the PC actually streams, not from the
     * tablet's screen. request.width/height describe the panel (1080x2400)
     * while the stream is the PC's aspect ratio (1080x1728), so the old
     * formula asked for 22.2 Mbit/s where 16.0 was meant - a 39% overshoot
     * that the climb happily walked into. Falls back to the panel size until
     * the first frame tells us better.
     */
    private fun capKbpsAt(fps: Int): Int {
        if (request.bitrateKbps > 0) return request.bitrateKbps
        val w = if (videoWidth > 0) videoWidth else request.width
        val h = if (videoHeight > 0) videoHeight else request.height
        // v0.3.42: 「自动」档的上限也要按 PC 报来的真实帧率算。旧代码一律
        // 用 wantFps=60 估，于是实际 30fps 的会话被允许爬到 60fps 的预算
        // （0.29 bit/像素），链路一有富余就超额要价，随后又被砍回来。
        val eff = if (request.fps in 5..120) fps else if (serverFps > 0) minOf(fps, serverFps) else fps
        return ((w.toLong() * h * eff) / 7 / 1000).toInt().coerceIn(6_000, 25_000)
    }
    /// Ceiling for the current stream rate; see [capKbpsAt].
    private val capKbps: Int get() = capKbpsAt(tunedFps)
    /**
     * 开局码率（v0.3.41）。
     *
     * 0.3.40 为了让"两边调了都没效果"这件事不再发生，把用户的真实选择
     * 原样塞进握手包——于是选了"清晰"（30 Mbit/s）的会话第一帧就要
     * 30 Mbit/s 的 IDR。IDR 天生是平均帧的三五倍，一条勉强够 10 Mbit/s
     * 的 WiFi 上它必然写不出去：电脑端日志每局都以
     * `video send stalled 2634 ms` 开场，画面先冻两秒，再砍两次码率，
     * 用户的感受就是"一连上就卡，延迟好几秒"。
     *
     * 现在用户选的值只当**上限**（[capKbps]），开局按 0.08 bit/像素走——
     * 桌面文字刚读得清的那条线，这台客户端 1080x1726@30 大约 4.6 Mbit/s。
     * 控制器每 2 秒最多上爬一步（v0.3.42 提速：离上限远就翻倍），链路
     * 撑得住的话十秒内就到用户设的上限；撑不住就停在实际能承受的地方，
     * 而不是一上来先噎死一次。
     */
    private val openKbps = run {
        val ceiling = if (request.bitrateKbps > 0) {
            minOf(request.bitrateKbps, capKbpsAt(wantFps))
        } else {
            capKbpsAt(wantFps)
        }
        // v0.3.42: 这里曾经用 [wantFps] 当基数，而「自动」档的 wantFps 是
        // 硬编码的 60——于是"0.08 bit/像素起步"在自动档实际是 0.16，开局
        // 码率正好翻倍（1080x1726 上是 9.3 而不是 4.6 Mbit/s）。0.3.41 只把
        // 固定 30fps 的档位修对了，选「自动」的人第一帧仍然在猛冲，最容易
        // 噎住的就是这一瞬间。自动档的真实帧率只有 PC 知道，保守按 30 起步：
        // 起步宁可软一点，剩下的由控制器往上爬。
        val openFps = if (request.fps in 5..120) request.fps else 30
        val comfortable = (request.width.toLong() * request.height * openFps / 12 / 1000)
            .toInt()
            .coerceIn(2_500, 20_000)
        minOf(ceiling, comfortable)
    }
    /// Rate the PC reports it is really streaming (MSG_RATE); 0 = not told.
    @Volatile private var serverKbps = 0
    @Volatile private var serverFps = 0
    /**
     * Mean cost, in ms, the PC measured for handing one frame to its socket.
     * v0.3.13: over TCP there is no frame loss to react to, so this is the
     * only honest congestion signal a viewer has. A healthy link measures
     * roughly one frame interval; a full send buffer measures hundreds.
     */
    @Volatile private var serverSendMs = 0
    /**
     * 链路排队（v0.3.42）：本帧比本次会话最快的一帧多走了多少毫秒。
     *
     * 这是"延迟在不在涨"的唯一实时指标。它不包含固定成本（编码、解码、
     * 显示合成、光速），只包含堵在网络和接收窗口里的那一部分——恰好就是
     * 我们唯一能通过码率/帧率策略改变的那一部分。
     */
    @Volatile private var linkQueueMs = 0
    /**
     * v0.3.43: 排队基线改成**滑动窗口**，不再用"本次会话最快的一帧"。
     *
     * 旧口径下这个数只增不减：一次卡顿把最差延迟抬高之后，除非再出现
     * 一帧比历史最快还快，否则读数永远停在高位——用户看到的就是"这个
     * 数一直在涨"，而它其实只是"和开机第一帧比慢了多少"。现在按 3 秒
     * 一格、留 5 格（15 秒）取最小值当基线，读数回答的是"比最近 15 秒
     * 最顺的一帧又堵了多少"，卡顿过去它会自己回到个位数。
     */
    private val lagSlotUs = LongArray(LAG_SLOTS) { Long.MAX_VALUE }
    private val lagSlotId = IntArray(LAG_SLOTS) { Int.MIN_VALUE }
    /**
     * v0.3.43: 链路堵住之后，接收缓冲里那些**已经过时**的帧。
     *
     * TCP 卡住两秒，恢复时会把这期间缓冲下来的帧一次性送到——如果照单
     * 全收，客户端就是把这 2 秒历史当成实时画面播一遍，此后每一帧都晚
     * 2 秒，直到下次重连。所以积压超过阈值就整帧丢掉，并且只等下一个
     * 关键帧（丢 P 帧会破坏参考链，必须从 IDR 重新开始）。
     */
    @Volatile private var awaitingIdr = false
    private var awaitingIdrSince = 0L
    private var backlogDropFrames = 0
    /**
     * v0.3.43: 出事的码率。一次 write 卡死后记下当时的码率，接下来一段
     * 时间里爬升的上限压在它下面——否则控制器十秒后又爬回同一堵墙，
     * 再卡一次、再砍一刀，画面就在"糊—卡—砍—爬"之间来回锯。
     */
    @Volatile private var stallWallKbps = 0
    @Volatile private var stallWallUntil = 0L
    /**
     * When the PC's own emergency cut last moved the rate under us.
     *
     * The host cuts 30% on its own when a write comes close to its one-second
     * timeout, and MSG_RATE makes us follow it. That follow is the same
     * congestion event, so it must start the same [CUT_COOLDOWN_MS] quiet
     * period - otherwise the host cuts once, we cut again two seconds later
     * on the same stale average, and the session ends up at half the bitrate
     * it needs.
     */
    @Volatile private var lastHostCutAt = 0L
    /// True once this session has retuned the stream at least once.
    @Volatile private var everTuned = false
    /**
     * Stream rate currently asked of the PC (MSG_TUNE), starting from
     * [openKbps]; the rate controller moves it within [1_500, capKbps].
     */
    @Volatile private var tunedFps = wantFps
    @Volatile private var tunedKbps = openKbps
    /// Latest SPS/PPS seen in the stream. Some encoders only send parameter
    /// sets once at startup, so a decoder rebuild must not depend on seeing
    /// them again in-band.
    @Volatile private var cachedSps: ByteArray? = null
    @Volatile private var cachedPps: ByteArray? = null
    private var videoWidth = 0
    private var videoHeight = 0
    /**
     * Video bytes received so far. v0.3.14: a still desktop reports zero
     * write cost and zero loss, so nothing on this side could tell the
     * controller that the link was only good for 4-5 Mbit/s - it climbed to
     * the ceiling within twenty seconds and stayed there, and the first drag
     * then asked for 22 Mbit on a 5 Mbit link. The bytes that actually
     * arrive are the only honest capacity measurement available here.
     */
    @Volatile private var arriveBytes = 0L
    /**
     * Best one-window throughput ever observed while the PC was streaming at
     * full tilt, in kbit/s. 0 = no sample yet (the climb then uses a
     * conservative default instead of the ceiling).
     */
    private var peakArriveKbps = 0
    private var sawFrame = false
    private val incoming = HashMap<Int, FileStore.Sink>()
    private val nextFileId = AtomicInteger(1)

    // Stats over the last second.
    private var statFrames = 0
    private var statBytes = 0L
    private var statSince = SystemClock.elapsedRealtime()

    fun start() {
        thread(name = "stream-client") {
            val error = try {
                run()
                null
            } catch (e: Exception) {
                // Session enders land here: record the full story before the
                // error text goes to the UI, or the cause is lost.
                if (!closed) DiagLog.w(TAG, "session ended by an exception", e)
                if (closed) null else friendly(e)
            }
            decoder?.release()
            decoder = null
            incoming.values.forEach { it.abort() }
            incoming.clear()
            if (!closed) {
                closed = true
                sender.shutdownNow()
                listener.onClosed(error)
            }
        }
    }

    /**
     * 界面上那一句话（v0.3.39）。
     *
     * BoringSSL 的原文——`Failure in SSL library, usually a protocol error
     * error:1e000065:...:BAD_DECRYPT ... DECRYPTION_FAILED_OR_BAD_RECORD_MAC`
     * ——只会让人以为是证书或配对出了问题。它其实只说明一件事：这条连接上
     * 收到的密文和手里的密钥对不上，也就是链路断了、或者被中间设备搅过。
     * 原文照旧写进诊断日志（上面那行 `session ended by an exception`），
     * 界面上只留人话。
     */
    private fun friendly(e: Exception): String {
        val text = e.message.orEmpty()
        // 已经是中文的（"电脑未允许这台客户端连接。"这类）原样给用户看。
        if (text.any { it.code > 0x2E80 }) return text
        return when {
            e is java.net.SocketTimeoutException -> "网络超时，正在重新连接…"
            text.contains("BAD_DECRYPT", true) ||
                text.contains("bad record mac", true) ||
                text.contains("SSL", true) -> "网络中断（数据校验失败），正在重新连接…"
            text.isNotEmpty() -> text
            else -> e.javaClass.simpleName
        }
    }

    fun close() {
        closed = true
        runCatching { socket?.close() }
        runCatching { udpSocket?.close() }
        udpTarget = null
        udpRetryAt = 0L
        runCatching { videoUdpSocket?.close() }
        sender.shutdownNow()
    }

    fun sendTouch(action: Int, pointerId: Int, x: Float, y: Float) = send { out ->
        // MSG_TOUCH payload = action + id + x + y; datagram packs action as the op byte.
        val body: (DataOutputStream) -> Unit = { d ->
            d.writeByte(pointerId and 0xff)
            d.writeFloat(x)
            d.writeFloat(y)
        }
        val udp = udpInput()
        if (action != Protocol.TOUCH_MOVE) {
            // A finger going down or up is state, not a sample: a lost up
            // leaves the PC holding the contact until the next touch. Send it
            // over UDP first - same socket and therefore the same ordering as
            // the moves it follows, so an up can never overtake its own move
            // and come back as a synthetic down - and then again over TCP,
            // which is delivered. Duplicates are harmless: the host drops a
            // repeated down and ignores an up for a contact it no longer has.
            if (udp != null) sendDatagram(udp, Protocol.MSG_TOUCH, action, 10, body)
            out.writeByte(Protocol.MSG_TOUCH)
            out.writeInt(10)
            out.writeByte(action)
            body(out)
            return@send
        }
        if (udp != null && sendDatagram(udp, Protocol.MSG_TOUCH, action, 10, body)) return@send
        out.writeByte(Protocol.MSG_TOUCH)
        out.writeInt(10)
        out.writeByte(action)
        body(out)
    }

    fun sendMouseMoveTo(x: Float, y: Float) = sendMouse(Protocol.MOUSE_MOVE_TO, 9) { out ->
        out.writeFloat(x)
        out.writeFloat(y)
    }

    fun sendMouseMoveBy(dx: Float, dy: Float) = sendMouse(Protocol.MOUSE_MOVE_BY, 9) { out ->
        out.writeFloat(dx)
        out.writeFloat(dy)
    }

    fun sendMouseButton(button: Int, pressed: Boolean) = sendMouse(Protocol.MOUSE_BUTTON, 3) { out ->
        out.writeByte(button)
        out.writeByte(if (pressed) 1 else 0)
    }

    fun sendScroll(dx: Float, dy: Float, finish: Boolean) = sendMouse(Protocol.MOUSE_SCROLL, 10) { out ->
        out.writeFloat(dx)
        out.writeFloat(dy)
        out.writeByte(if (finish) 1 else 0)
    }

    fun sendKey(keysym: Int, pressed: Boolean) = send { out ->
        out.writeByte(Protocol.MSG_KEY)
        out.writeInt(5)
        out.writeInt(keysym)
        out.writeByte(if (pressed) 1 else 0)
    }

    /** Presses and releases [keysym] while holding [modifiers]. */
    fun tapKey(keysym: Int, modifiers: Collection<Int> = emptyList()) {
        modifiers.forEach { sendKey(it, true) }
        sendKey(keysym, true)
        sendKey(keysym, false)
        modifiers.reversed().forEach { sendKey(it, false) }
    }

    fun sendClipboard(text: String) = send { out ->
        val bytes = text.toByteArray(Charsets.UTF_8)
        out.writeByte(Protocol.MSG_CLIPBOARD)
        out.writeInt(bytes.size)
        out.write(bytes)
    }

    /**
     * Ask the host to stop (hidden = true) or resume (false) baking the
     * pointer into the frames. Used by the touch mode so the real Windows
     * arrow doesn't chase the finger around the picture.
     */
    fun sendCursorHidden(hidden: Boolean) = send { out ->
        out.writeByte(Protocol.MSG_CURSOR_HIDDEN)
        out.writeInt(1)
        out.writeByte(if (hidden) 1 else 0)
    }

    /** Streams a file to the host on a background thread. */
    fun sendFile(name: String, size: Long, open: () -> InputStream) {
        val id = nextFileId.getAndIncrement()
        thread(name = "file-send") {
            var transfer = Transfer(id, name, incoming = false, size = size, done = 0, state = TransferState.RUNNING)
            listener.onTransfer(transfer)
            val ok = try {
                open().use { input ->
                    val nameBytes = name.toByteArray(Charsets.UTF_8).take(1000).toByteArray()
                    sendBlocking { out ->
                        out.writeByte(Protocol.MSG_FILE_BEGIN)
                        out.writeInt(14 + nameBytes.size)
                        out.writeInt(id)
                        out.writeLong(size)
                        out.writeShort(nameBytes.size)
                        out.write(nameBytes)
                    }
                    val buf = ByteArray(Protocol.FILE_CHUNK)
                    var lastReport = 0L
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        if (n == 0) continue
                        // One chunk per write so touches and keyframe requests interleave.
                        sendBlocking { out ->
                            out.writeByte(Protocol.MSG_FILE_DATA)
                            out.writeInt(4 + n)
                            out.writeInt(id)
                            out.write(buf, 0, n)
                        }
                        transfer = transfer.copy(done = transfer.done + n)
                        val now = SystemClock.elapsedRealtime()
                        if (now - lastReport > 150) {
                            lastReport = now
                            listener.onTransfer(transfer)
                        }
                    }
                }
                true
            } catch (e: Exception) {
                DiagLog.w(TAG, "sending $name failed", e)
                false
            }
            runCatching {
                sendBlocking { out ->
                    out.writeByte(Protocol.MSG_FILE_END)
                    out.writeInt(5)
                    out.writeInt(id)
                    out.writeByte(if (ok) 0 else 1)
                }
            }
            listener.onTransfer(transfer.copy(state = if (ok) TransferState.DONE else TransferState.FAILED))
        }
    }

    /**
     * Asks the PC for a fresh keyframe. Throttled: an unthrottled flood
     * forces the encoder into a new IDR per frame, and huge IDRs are exactly
     * what burst-loses packets on WiFi — the cure must not amplify the
     * disease. A loss-triggered request waits 2.5 s between asks (the PC's
     * GOP is one second, so most losses heal on their own); the bootstrap
     * and the decoder watchdog pass [urgent] to skip the long wait.
     */
    fun requestKeyframe(urgent: Boolean = false) {
        val now = SystemClock.elapsedRealtime()
        if (now - lastKeyframeReq < if (urgent) 1_000 else 2_500) return
        lastKeyframeReq = now
        send { out ->
            out.writeByte(Protocol.MSG_KEYFRAME)
            out.writeInt(0)
        }
    }

    /** Asks the PC to re-pace the stream (fps + kbit/s) without reconnecting. */
    private fun sendTune(fps: Int, kbps: Int) = send { out ->
        out.writeByte(Protocol.MSG_TUNE)
        out.writeInt(6)
        out.writeShort(fps)
        out.writeInt(kbps)
    }

    /** Gives up on UDP video: the PC moves the stream to TCP instead. */
    private fun sendUdpVideoOff() = send { out ->
        out.writeByte(Protocol.MSG_UDP_VIDEO_OFF)
        out.writeInt(0)
    }

    private fun sendMouse(op: Int, length: Int, body: (DataOutputStream) -> Unit) = send { out ->
        val udp = udpInput()
        // Only events that the next one supersedes go over UDP. A button is a
        // pair with state on the PC (down then up): losing or reordering it
        // leaves the button stuck down, so it takes TCP. Moves are absolute
        // and wheel deltas are additive - a lost one is simply not noticed,
        // and they are the high-rate events that need the fast path (v0.3.23).
        val lossyOk = op == Protocol.MOUSE_MOVE_TO ||
            op == Protocol.MOUSE_MOVE_BY ||
            op == Protocol.MOUSE_SCROLL
        if (udp != null && lossyOk && sendDatagram(udp, Protocol.MSG_MOUSE, op, length, body)) {
            return@send
        }
        out.writeByte(Protocol.MSG_MOUSE)
        out.writeInt(length)
        out.writeByte(op)
        body(out)
    }

    /** Serializes one small input message into a UDP datagram. */
    private fun sendDatagram(
        udp: DatagramSocket,
        msg: Int,
        op: Int,
        length: Int,
        body: (DataOutputStream) -> Unit,
    ): Boolean {
        return try {
            val payload = ByteArrayOutputStream(length)
            val d = DataOutputStream(payload)
            d.writeByte(op)
            body(d)
            d.flush()
            val bytes = ByteArray(5 + length)
            bytes[0] = msg.toByte()
            putInt(bytes, 1, length)
            System.arraycopy(payload.toByteArray(), 0, bytes, 5, length)
            sendUdp(udp, bytes)
            true
        } catch (e: Exception) {
            DiagLog.d(TAG, "udp datagram failed; falling back to TCP", e)
            false
        }
    }

    private fun putInt(b: ByteArray, off: Int, v: Int) {
        b[off] = (v ushr 24).toByte(); b[off + 1] = (v ushr 16).toByte()
        b[off + 2] = (v ushr 8).toByte(); b[off + 3] = v.toByte()
    }

    private fun putFloat(b: ByteArray, off: Int, v: Float) {
        putInt(b, off, java.lang.Float.floatToIntBits(v))
    }

    /**
     * A datagram socket bound to the same address family as [host].
     *
     * A socket bound to the IPv4 wildcard (what `DatagramSocket()` does)
     * cannot even send to an IPv6 peer — the kernel answers "Address family
     * not supported", so a remote session over IPv6 connected on TCP but the
     * video probe never left the phone and no video ever came back.
     */
    private fun udpSocketFor(host: java.net.InetAddress): DatagramSocket {
        val wildcard = if (host is java.net.Inet6Address) {
            java.net.InetAddress.getByName("::")
        } else {
            java.net.InetAddress.getByName("0.0.0.0")
        }
        val socket = DatagramSocket(null)
        // Large enough for a whole keyframe burst; see the note at the video
        // socket below. Set before bind because some kernels size it there.
        runCatching { socket.receiveBufferSize = 8 shl 20 }
        socket.bind(java.net.InetSocketAddress(wildcard, 0))
        return socket
    }

    /** One datagram per input event; a failure parks UDP for [UDP_RETRY_NS]. */
    private fun sendUdp(udp: DatagramSocket, bytes: ByteArray) {
        try {
            udp.send(DatagramPacket(bytes, bytes.size))
        } catch (e: Exception) {
            DiagLog.d(TAG, "udp input failed, retrying in 5 s", e)
            runCatching { udp.close() }
            if (udpSocket === udp) udpSocket = null
            udpRetryAt = System.nanoTime() + UDP_RETRY_NS
        }
    }

    /**
     * The UDP input socket, rebuilt once the retry backoff expires.
     *
     * Without this a single failed send (one burst of WiFi loss, a roaming AP,
     * a NAT rebind) disabled UDP for the rest of the session, and every move
     * paid the TCP queue - input felt sticky for no visible reason.
     */
    private fun udpInput(): DatagramSocket? {
        udpSocket?.let { return it }
        val target = udpTarget ?: return null
        // Difference, not comparison: nanoTime may be negative and wraps.
        if (udpRetryAt == 0L || System.nanoTime() - udpRetryAt < 0) return null
        return try {
            udpSocketFor(target.address).also {
                it.connect(target)
                udpSocket = it
                udpRetryAt = 0L
                DiagLog.i(TAG, "udp input re-established on port ${target.port}")
            }
        } catch (e: Exception) {
            DiagLog.d(TAG, "udp input still unavailable", e)
            udpRetryAt = System.nanoTime() + UDP_RETRY_NS
            null
        }
    }

    /** Queues a small message; never blocks the caller (UI thread). */
    private fun send(block: (DataOutputStream) -> Unit) {
        val out = output ?: return
        if (closed) return
        runCatching {
            sender.execute {
                try {
                    synchronized(out) {
                        block(out)
                        out.flush()
                    }
                } catch (e: IOException) {
                    DiagLog.d(TAG, "send failed", e)
                }
            }
        }
    }

    /** Writes on the calling (background) thread. */
    private fun sendBlocking(block: (DataOutputStream) -> Unit) {
        val out = output ?: throw IOException("not connected")
        if (closed) throw IOException("closed")
        synchronized(out) {
            block(out)
            out.flush()
        }
    }

    /** A connected plain socket to [addr], set up the way this link needs. */
    private fun dial(addr: InetAddress, timeoutMs: Int): Socket {
        val s = Socket()
        socket = s
        try {
            s.tcpNoDelay = true
            // v0.3.12: cap the kernel receive window. Left alone, Linux
            // grows SO_RCVBUF towards tcp_rmem's ceiling (6 MB on most
            // Android builds) as soon as this side reads slower than the
            // PC sends - and TCP cannot discard what it has already
            // accepted, so a 3-second hiccup used to cost 3 seconds of
            // catch-up *plus* however much the window had swallowed.
            // 128 KiB is roughly 8x this link's bandwidth-delay product
            // (6 Mbit/s, 20 ms), so it never limits throughput; it only
            // bounds the damage. Must be set before connect(), because
            // the window scale factor is negotiated in the handshake.
            runCatching { s.receiveBufferSize = TCP_RECV_BUFFER }
            s.connect(InetSocketAddress(addr, port), timeoutMs)
            return s
        } catch (e: Exception) {
            try { s.close() } catch (_: Exception) {}
            if (socket === s) socket = null
            throw e
        }
    }

    /** TLS to the PC; returns the socket and the PC's pairing code. */
    private fun secureConnect(): Pair<SSLSocket, String> {
        var raw: Socket? = null
        var lastError: Exception? = null
        // 实际拨通的端口：域名入口可能带自己的非常规端口，
        // TLS 包装和记账都要用它而不是顶层端口。
        var connectedPort = port

        // v0.3.21: dial the address this name resolved to last time before
        // asking DNS, so reconnecting to a PC that has not moved costs no
        // lookup at all. Bounded to HINT_TIMEOUT_MS on purpose: a stale
        // address (DDNS moved, the router handed it out again) must cost a
        // hiccup, not a failed connection.
        // v0.5.7: the saved plan first - IPv4, IPv6, then the domain. Each
        // entry is the same machine, so the cheap failure here saves the user
        // from a dead address in the list. (v0.6.5: the txt:// entry is gone.)
        for (a in plan) {
            val value = a.value.trim()
            if (value.isEmpty()) continue
            if (a.kind == "txt") {
                // txt:// 已随 v0.6.5 移除：旧记录里可能还残留这种入口，
                // 直接跳过（读写两侧都会清掉，这里只是保险）。
                continue
            }
            val timeout = if (a.kind == "name") CONNECT_TIMEOUT_MS else HINT_TIMEOUT_MS
            try {
                val addr = InetAddress.getByName(value)
                raw = dial(addr, timeout)
                resolvedAddress = addr.hostAddress.orEmpty().substringBefore('%')
                connectedPort = a.port
                attempts.add(value to true)
                DiagLog.i(TAG, "connected to $value (${a.kind}) at $resolvedAddress in plan order")
                break
            } catch (e: Exception) {
                attempts.add(value to false)
                lastError = e
                DiagLog.i(TAG, "$value (${a.kind}) did not answer in ${timeout}ms")
            }
        }

        val hint = hintAddress.trim().takeIf { raw == null && it.isNotEmpty() }
        if (hint != null) {
            try {
                raw = dial(InetAddress.getByName(hint), HINT_TIMEOUT_MS)
                resolvedAddress = hint
                DiagLog.i(TAG, "connected to last known address $hint")
            } catch (e: Exception) {
                lastError = e
                DiagLog.i(TAG, "last known address $hint did not answer in ${HINT_TIMEOUT_MS}ms, resolving $host")
            }
        }

        if (raw == null) {
            // Try every address the name resolves to (a domain may have both
            // A and AAAA records; a bare IPv6 literal resolves to itself).
            val addresses: Array<InetAddress> = InetAddress.getAllByName(host)
            for (addr in addresses) {
                // The hint was tried a moment ago; retrying the same address
                // would only add another full timeout before giving up.
                if (hint != null && addr.hostAddress.orEmpty().substringBefore('%') == hint) continue
                try {
                    raw = dial(addr, CONNECT_TIMEOUT_MS)
                    // Which of the A/AAAA records actually answered.
                    resolvedAddress = addr.hostAddress.orEmpty().substringBefore('%')
                    break
                } catch (e: Exception) {
                    lastError = e
                }
            }
        }
        val connected = raw ?: run {
            throw lastError ?: IOException("无法连接 $host:$port")
        }
        resolvedPort = connectedPort
        val tm = CapturingTrustManager()
        val ctx = SSLContext.getInstance("TLS").apply { init(null, arrayOf(tm), null) }
        val s = ctx.socketFactory.createSocket(connected, host, connectedPort, true) as SSLSocket
        socket = s
        s.useClientMode = true
        s.soTimeout = 15_000
        s.startHandshake()
        val cert = tm.certificate ?: throw IOException("the PC sent no certificate")
        val fingerprint = sha256(cert.encoded)
        val fp = fingerprint.toHex()
        peerFingerprint = fp
        val code = pairingCode(fingerprint)
        if (!trust.isTrusted(fp)) {
            // A USB cable can't be intercepted; on WiFi the user compares codes.
            val viaUsb = host == "127.0.0.1" || host == "::1" || host == "localhost"
            if (!viaUsb) {
                val answer = CompletableFuture<Boolean>()
                listener.onVerifyPc(code) { answer.complete(it) }
                val ok = runCatching { answer.get(3, TimeUnit.MINUTES) }.getOrDefault(false)
                if (!ok) throw IOException("cancelled: the PC's code wasn't confirmed")
            }
            pendingTrust = fp
        }
        return s to code
    }

    /**
     * 读超时不是断线（v0.3.41）。
     *
     * 0.3.39 给 socket 装了 6 秒 soTimeout 用来发现死链，可它同时把"卡一下"
     * 也算成了"死掉了"：TCP 一次重传退避就能安静 1–3 秒，WiFi 上抖一下、
     * 路由器换信道更是常有的事。超时一抛，`readLoop` 外层就把整个会话拆掉，
     * 客户端重新握手、重建解码器、等新 IDR——而链路两秒后就恢复了。诊断日志
     * 里 `SocketTimeoutException: Read timed out` / `EOFException` /
     * `Connection reset` 轮流出现、一分钟断四五次，就是这么来的。
     *
     * 所以超时要在**流这一层**吃掉，不能写在循环里：超时可能落在一条消息
     * 的中间（读到了 type、还没读完 payload），在循环里 continue 会让流
     * 错位，之后读出来的全是垃圾。包一层流，对上层来说"只是这次读慢了点"。
     *
     * 只有连续 [SILENT_GIVE_UP_MS] 一个字节都没收到才真的放弃——那时电脑
     * 那边的看门狗（20 秒）也基本要关 socket 了。
     */
    private class PatientInput(private val inner: InputStream) : InputStream() {
        private var lastByteAt = SystemClock.elapsedRealtime()

        /** 沉默时间超过预算：让超时照原样抛出去，会话正常收尾重连。 */
        private fun giveUp(): Boolean =
            SystemClock.elapsedRealtime() - lastByteAt >= SILENT_GIVE_UP_MS

        override fun read(): Int {
            while (true) {
                try {
                    val b = inner.read()
                    if (b >= 0) lastByteAt = SystemClock.elapsedRealtime()
                    return b
                } catch (e: SocketTimeoutException) {
                    if (giveUp()) throw e
                }
            }
        }

        override fun read(b: ByteArray, off: Int, len: Int): Int {
            while (true) {
                try {
                    val n = inner.read(b, off, len)
                    if (n > 0) lastByteAt = SystemClock.elapsedRealtime()
                    return n
                } catch (e: SocketTimeoutException) {
                    if (giveUp()) throw e
                }
            }
        }

        override fun available(): Int = inner.available()

        override fun close() = inner.close()
    }

    /** Fingerprint to remember once the PC accepts us. */
    private var pendingTrust: String? = null

    private fun run() {
        val (s, code) = secureConnect()
        val out = DataOutputStream(BufferedOutputStream(s.getOutputStream(), 1 shl 16))
        val input = DataInputStream(BufferedInputStream(PatientInput(s.getInputStream()), 1 shl 14))
        // v0.3.43: 新会话清掉上一轮的积压标记与延迟基线。留着 awaitingIdr
        // 会把本会话的第一帧当"积压"丢掉；留着旧基线会让排队读数一开局
        // 就带一个和历史最快帧的差。
        awaitingIdr = false
        awaitingIdrSince = 0L
        backlogDropFrames = 0
        stallWallKbps = 0
        stallWallUntil = 0L
        lagSlotUs.fill(Long.MAX_VALUE)
        lagSlotId.fill(Int.MIN_VALUE)
        linkQueueMs = 0

        val name = "${Build.MANUFACTURER} ${Build.MODEL}".trim()
            .replaceFirstChar { it.uppercase() }
            .toByteArray(Charsets.UTF_8).take(60).toByteArray()
        val viaUsb = host == "127.0.0.1" || host == "::1" || host == "localhost"
        // 指针由谁画（v0.7.4 起可选）：
        //   * 默认——FLAG_CURSOR_OVERLAY：主机把箭头烘焙进帧里。延迟最低，
        //     代价是指针刷新率 = 视频帧率，鼠标每动一下都要重编一整幅画面。
        //   * 本机绘制——FLAG_CURSOR_CHANNEL：主机不烘焙，位置与真实光标位图
        //     走 MSG_CURSOR。桌面静止时没有任何视频要编。
        // 两个标志互斥：同时发会让主机按烘焙处理，而本机又画一遍 = 双箭头。
        var flags = if (request.localPointer) {
            Protocol.FLAG_CURSOR_CHANNEL
        } else {
            Protocol.FLAG_CURSOR_OVERLAY
        }
        if (!viaUsb) flags = flags or Protocol.FLAG_UDP_INPUT
        if (request.clipboard) flags = flags or Protocol.FLAG_CLIPBOARD
        // v0.5.7: ask the PC for its address table. IPv4 and IPv6 cannot be
        // derived from one another - an IPv4 packet has no room for an IPv6
        // literal - so whichever family this session did not use can only come
        // from the PC itself.
        flags = flags or Protocol.FLAG_WANT_ADDRS
        // Codec negotiation: only advertise HEVC / AV1 when this device has a
        // decoder for it. The host still decides - it falls back to H.264 if
        // its GPU can't encode what we asked for.
        if (DecoderLimits.supports(MediaFormat.MIMETYPE_VIDEO_HEVC)) {
            flags = flags or Protocol.FLAG_HEVC
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q &&
            DecoderLimits.supports(MediaFormat.MIMETYPE_VIDEO_AV1)
        ) {
            flags = flags or Protocol.FLAG_AV1
        }
        out.write(Protocol.MAGIC)
        out.writeByte(Protocol.VERSION)
        out.writeShort(request.width)
        out.writeShort(request.height)
        out.writeShort(request.dpi)
        out.writeByte(flags)
        // v0.3.40：发用户真正的选择，0 表示"自动，交给 PC 决定"。
        // 旧代码这里永远发具体数字（wantFps 在自动时硬编码 60、码率是开场
        // 值 3000），而 PC 侧的逻辑是"握手包里有数就完全听它的"，于是 PC 上
        // 那两栏设置在任何会话里都没生效过。想"自动"就必须真的传 0。
        //
        // v0.3.41：码率这一格发的是**开局值**，不是用户设的上限。
        // 0.3.40 直接把上限发过去，"清晰"档 30 Mbit/s 的第一个 IDR 就把
        // 链路噎住两秒。用户设的数由本机的 [capKbps] 守住，控制器会爬上去。
        out.writeByte(request.fps)
        out.writeInt(openKbps)
        out.writeByte(name.size)
        out.write(name)
        out.write(trust.deviceId())
        // v0.6.0: which monitor to show. The PC refuses rather than handing
        // over the other screen, because a wrong screen with two viewers is
        // much harder to notice than a refusal.
        out.writeByte(request.screen)
        out.flush()

        // The PC may ask its user first (new tablet on WiFi).
        s.soTimeout = 0
        while (true) {
            when (input.readUnsignedByte()) {
                Protocol.AUTH_OK -> break
                Protocol.AUTH_PENDING -> listener.onWaitingForApproval(code)
                else -> throw IOException("电脑未允许这台客户端连接。")
            }
        }
        pendingTrust?.let { trust.trust(it, host) }
        // The approval wait above must never time out (the PC's user may be
        // away for minutes); everything from here on must. Without this the
        // socket kept the timeout-free setting for the whole session, so a
        // dead host produced a permanently frozen picture instead of a
        // reconnect. The strict limit is armed once the first picture is in -
        // see STARTUP_READ_TIMEOUT_MS for why the start needs a wider one.
        s.soTimeout = STARTUP_READ_TIMEOUT_MS
        var videoTimeoutArmed = false

        val magic = ByteArray(4)
        input.readFully(magic)
        if (!magic.contentEquals(Protocol.MAGIC)) throw IOException("not an Extendo PC")
        val version = input.readUnsignedByte()
        // v7 only. An older host answers with 6, and "please update the PC"
        // is far more useful than a decode error three frames later.
        if (version < Protocol.VERSION) {
            throw IOException("电脑端应用版本过旧（协议 v$version）。请在电脑上更新 Extendo。")
        }
        val videoW = input.readUnsignedShort()
        val videoH = input.readUnsignedShort()
        val codec = input.readUnsignedByte()
        // Which MIME / decoder to use for this stream. H.264 is always valid;
        // HEVC/AV1 only appear when the host's GPU could encode them *and* we
        // advertised the matching flag above (so we must have a decoder).
        streamMime = when (codec) {
            Protocol.CODEC_H265 -> MediaFormat.MIMETYPE_VIDEO_HEVC
            Protocol.CODEC_AV1 -> MediaFormat.MIMETYPE_VIDEO_AV1
            Protocol.CODEC_H264 -> MediaFormat.MIMETYPE_VIDEO_AVC
            else -> throw IOException("unsupported codec $codec")
        }
        // Pick a decoder that plays this MIME. The classic AVC path keeps using
        // the name chosen up-front; HEVC/AV1 re-pick here because the host only
        // offers those when we can decode them, so a first candidate must exist.
        if (streamMime != MediaFormat.MIMETYPE_VIDEO_AVC) {
            decoderName = DecoderLimits.candidatesFor(streamMime).firstOrNull()
        }
        DiagLog.i(TAG, "host chose codec $codec ($streamMime); decoder = $decoderName")
        listener.onCodecNegotiated(streamMime, decoderName)
        val udpPort = input.readUnsignedShort()
        // v7: why the session was refused, which monitor it got, and the list.
        val deny = input.readUnsignedByte()
        val assigned = input.readUnsignedByte()
        if (deny != Protocol.DENY_NONE) {
            throw IOException(
                when (deny) {
                    Protocol.DENY_SCREEN_BUSY ->
                        "这块屏正在被另一台设备使用。换一块屏，或等对方先断开。"
                    Protocol.DENY_NO_SUCH_SCREEN ->
                        "电脑没有这块屏。只接一块显示器时请选「主屏」。"
                    Protocol.DENY_HOST_BUSY ->
                        "这台电脑正在被另一台设备使用（Extendo 一次只接一路）。等对方断开再连。"
                    else -> "电脑拒绝了这次连接。"
                }
            )
        }
        setVideoSize(videoW, videoH)
        val screenCount = input.readUnsignedByte()
        repeat(screenCount) {
            input.readUnsignedShort()
            input.readUnsignedShort()
            input.readUnsignedByte()
        }
        DiagLog.i(TAG, "showing monitor $assigned of $screenCount")
        if (udpPort != 0) {
            val target = InetSocketAddress(s.inetAddress, udpPort)
            udpTarget = target
            try {
                val udp = udpSocketFor(s.inetAddress)
                udp.connect(target)
                udpSocket = udp
                DiagLog.i(TAG, "mouse/touch input over UDP $udpPort")
            } catch (e: Exception) {
                DiagLog.d(TAG, "udp input unavailable; input stays on TCP", e)
                // Keep trying: a transient address-family or buffer problem
                // should not cost the whole session the fast path.
                udpRetryAt = System.nanoTime() + UDP_RETRY_NS
            }
        }
        output = out
        // Video over UDP: bind a receive port, tell the PC over the reliable
        // stream, and reassemble RS-protected frames. UDP then carries ALL
        // video (Sunshine-style): no TCP fallback on this path.
        if (flags and Protocol.FLAG_UDP_VIDEO != 0) {
            try {
                // A 125 KiB keyframe arrives as ~110 datagrams back to back
                // (~160 KB in a few milliseconds). The kernel default receive
                // buffer is a few hundred KB at best, so a millisecond of
                // scheduling delay drops whole slices of the IDR — the visible
                // symptom is heavy mosaic plus a keyframe request per frame.
                // Same address family as the host (IPv6 remote sessions).
                val vu = udpSocketFor(s.inetAddress)
                videoUdpSocket = vu
                // One probe from the video socket itself: it punches a NAT
                // hole and tells the PC which address replies must go to
                // (the TCP peer IP can be wrong behind NAT).
                runCatching {
                    val probe = ByteArray(16)
                    probe[0] = 0x56
                    "EXT01".toByteArray().copyInto(probe, 1)
                    vu.send(DatagramPacket(probe, probe.size, s.inetAddress, udpPort))
                    DiagLog.i(TAG, "UDP video probe sent to ${s.inetAddress.hostAddress}:$udpPort")
                }.onFailure { DiagLog.d(TAG, "UDP video probe failed", it) }
                sendBlocking { vout ->
                    vout.writeByte(Protocol.MSG_UDP_VIDEO)
                    vout.writeInt(2)
                    vout.writeShort(vu.localPort)
                }
                thread(name = "video-udp") {
                    // A dead video thread means a dead process on Android
                    // (uncaught exception): any bug in reassembly would take
                    // the whole app down instead of just the stream.
                    runCatching { receiveVideoUdp(vu) }.onFailure {
                        DiagLog.e(TAG, "video-udp thread crashed", it)
                    }
                }
                DiagLog.i(
                    TAG,
                    "video over UDP (local port ${vu.localPort}, receive buffer ${vu.receiveBufferSize / 1024} KiB)",
                )
            } catch (e: Exception) {
                DiagLog.d(TAG, "udp video unavailable; video stays on TCP", e)
            }
        }
        listener.onConnected()
        // Master fuse: tells a dead stream apart from a broken decoder.
        //  - Frames keep arriving but the surface has not changed for ~5 s:
        //    the codec is wedged (some vendor decoders eat one or two frames
        //    then never emit again). Climb the fallback ladder and rebuild.
        //  - Nothing arrives at all: the stream itself is stalled, so a
        //    rebuild cannot help - nudge the encoder for a keyframe instead.
        // The old rule ("no frame queued for 8 s") rebuilt the decoder on
        // every pause in the stream, which is why the picture went black and
        // came back frozen instead of just holding still.
        thread(name = "decode-watchdog") {
            runCatching {
            var rebuilds = 0
            var lastRebuildAt = SystemClock.elapsedRealtime()
            var lastNudgeAt = 0L
            // Newest render count seen, and when it last moved. Used for the
            // last-resort reconnect: a picture that has not changed for twenty
            // seconds is dead however healthy the surrounding counters look.
            var lastRenderedSeen = 0
            var lastRenderAt = SystemClock.elapsedRealtime()
            // cumulative fed count when the current render stall began; -1
            // while the decoder is rendering normally
            var fedAtStallStart = -1L
            while (!closed) {
                try {
                    Thread.sleep(1000)
                } catch (_: InterruptedException) {
                    return@thread
                }
                val now = SystemClock.elapsedRealtime()
                // Give a fresh decoder a few seconds to produce its first
                // frame before judging it.
                if (now - lastRebuildAt < 4000) continue
                val dec = decoder
                if (dec != null && dec.rendered > lastRenderedSeen) {
                    lastRenderedSeen = dec.rendered
                    lastRenderAt = now
                }
                // Last resort (v0.3.15). Eight seconds of silence is caught by
                // the socket read timeout; this catches what a timeout cannot
                // see - frames still trickling in but nothing reaching the
                // surface, or a reader blocked behind a lock. Either way the
                // session cannot heal itself, so end it here: close() unblocks
                // the reader, onClosed runs, and the activity reconnects two
                // seconds later instead of leaving a frozen picture up forever.
                val lastSign = maxOf(lastVideoArrivalAt, lastRenderAt)
                if (now - lastSign >= FROZEN_RECONNECT_MS) {
                    DiagLog.e(
                        TAG,
                        "no picture for ${(now - lastSign) / 1000}s " +
                            "(video ${(now - lastVideoArrivalAt) / 1000}s ago, " +
                            "render ${(now - lastRenderAt) / 1000}s ago); forcing a reconnect",
                    )
                    close()
                    return@thread
                }
                if (dec == null) {
                    // No decoder yet means not a single frame arrived: the
                    // first IDR was lost beyond parity's reach (or never
                    // sent). Nudge for a keyframe - without a decoder the
                    // rest of this watchdog has nothing to judge, and in
                    // v0.3.5 a black screen here never nudged at all, so the
                    // viewer sat silent until the user quit.
                    if (videoOverUdp && now - lastNudgeAt >= 2000) {
                        lastNudgeAt = now
                        DiagLog.w(TAG, "no decoder yet; asking the PC for a keyframe")
                        requestKeyframe(urgent = true)
                    }
                    continue
                }
                if (now - lastVideoArrivalAt >= 8000) {
                    // Starved: nothing came out of the PC (idle screen, or
                    // the producer stalled). A rebuild cannot help and only
                    // burns the fallback ladder plus the decoder's reference
                    // frames — the frozen green picture. Keep asking for a
                    // keyframe; if the decoder is truly wedged, the PC's
                    // keyframe response arrives and fails to render, which
                    // is handled further below (fed >= 5 while nothing
                    // renders).
                    if (now - lastNudgeAt >= 2000) {
                        lastNudgeAt = now
                        DiagLog.w(TAG, "no video arriving for ${(now - lastVideoArrivalAt) / 1000}s; asking the PC for a keyframe")
                        requestKeyframe(urgent = true)
                    }
                    continue
                }
                val lastRender = dec.lastRenderedAt()
                // 6 s, not 4: the PC now re-sends the last frame once a second
                // while the screen is idle, so a healthy decoder always has a
                // fresh render to show. Anything longer than a few beats of
                // that heartbeat really is a wedged decoder.
                if (now - lastRender < 6000) {
                    fedAtStallStart = -1L
                    // Picture is moving.
                    if (dec.rendered > 30 && variantReported != decoderVariant) {
                        variantReported = decoderVariant
                        listener.onDecoderConfig(decoderName, decoderVariant)
                    }
                    continue
                }
                // The surface has been frozen for >4 s while video was still
                // arriving recently (pure starvation was handled above).
                // Judge by what happened DURING the stall, never by lifetime
                // totals: a decoder that rendered everything it was fed and
                // then went quiet is perfectly healthy - the screen is just
                // idle. Lifetime counters (fed 279, rendered 279, "rendered
                // < 30") used to descend the ladder on the first idle pause
                // and burn through every codec within minutes.
                if (fedAtStallStart < 0) fedAtStallStart = dec.offered.toLong()
                // Judge on what the *network* handed over, not on what the
                // codec swallowed: a wedged MediaTek decoder accepts nothing,
                // so a `fed`-based test sees "starving" and nudges for a
                // keyframe forever instead of climbing the ladder.
                val fedDuringStall = dec.offered - fedAtStallStart.toInt()
                if (fedDuringStall < 8) {
                    // Hardly anything arrived since the stall began: the
                    // decoder is starving, not broken. The keyframe responses
                    // (1 frame per nudge) also land here. Nudge and wait.
                    if (now - lastNudgeAt >= 2000) {
                        lastNudgeAt = now
                        DiagLog.w(
                            TAG,
                            "no rendered frame for ${(now - lastRender) / 1000}s but only $fedDuringStall frames arrived; " +
                                "asking the PC for a keyframe",
                        )
                        requestKeyframe(urgent = true)
                    }
                    continue
                }
                // Frames kept arriving throughout the stall and none could be
                // rendered: the decoder itself is broken. Climb the ladder:
                // realtime priority first, then the low-latency key, then the
                // codec itself (hardware first, software decoder last).
                if (decoderVariant > VideoDecoder.VARIANT_PLAIN) {
                    decoderVariant--
                    DiagLog.w(
                        TAG,
                        "decoder took $fedDuringStall frames during the stall and rendered none; " +
                            "retrying with variant $decoderVariant",
                    )
                } else if (switchCodec()) {
                    DiagLog.w(TAG, "decoder $decoderName is unusable on this device; falling back to the next codec")
                }
                rebuilds++
                DiagLog.w(
                    TAG,
                    "no rendered frame for ${(now - lastRender) / 1000}s " +
                        "(rebuild #$rebuilds, fed ${dec.fed}, rendered ${dec.rendered}); restarting the decoder",
                )
                dropDecoder()
                lastRebuildAt = now
                fedAtStallStart = -1L
                requestKeyframe(urgent = true)
            }
            }.onFailure { DiagLog.e(TAG, "decode-watchdog crashed", it) }
        }

        // Rate control (Sunshine's model): the frame rate is the user's
        // choice and never drifts, the bit budget follows the link.
        //
        // v0.3.9 rewrote this. The old loop had two fatal habits:
        //  * it started from a hardcoded 12 Mbit/s even when the PC had
        //    opened the stream at 3, so its first "reduction" to 9 Mbit/s was
        //    a 3x increase - real congestion, 6% frame loss, mosaic;
        //  * it only ever cut (the raise branch required tunedKbps < startKbps
        //    and startKbps *was* the phantom 12 Mbit/s), so a link that had
        //    one bad patch stayed at 1.6 Mbit/s - the mushy picture.
        // Now: open at a modest rate both sides agree on, cut hard on loss,
        // and climb back 25% at a time once the link is clean for two windows.
        thread(name = "rate-control") {
            runCatching {
            val connectedAt = SystemClock.elapsedRealtime()
            var lastAt = connectedAt
            var lastRendered = 0
            var lastArrived = 0
            var lastArriveBytes = 0L
            var lastCutAt = 0L
            /** When the bitrate was last *raised*; see [CLIMB_COOLDOWN_MS]. */
            var lastClimbAt = 0L
            /** When the bitrate itself was last cut; see [CUT_COOLDOWN_MS]. */
            var lastKbpsCutAt = 0L
            /** Last time the frame-rate ladder moved (it must not flap). */
            var lastFpsStepAt = 0L
            var cleanStreak = 0
            // How long the link has delivered no complete frames at all.
            var starvedSince = 0L
            while (!closed) {
                try {
                    Thread.sleep(2000)
                } catch (_: InterruptedException) {
                    return@thread
                }
                val now = SystemClock.elapsedRealtime()
                // Lock-free: see the note on [decoder]. A rate controller that
                // blocks on the decoder lock stops reporting exactly when the
                // link needs the report.
                val dec = decoder
                val dt = (now - lastAt) / 1000f
                if (now - connectedAt < 8000 || dec == null || dt < 1.2f) {
                    lastAt = now
                    lastRendered = dec?.rendered ?: 0
                    lastArrived = arrivedFrames
                    lastArriveBytes = arriveBytes
                    continue
                }
                val renderedFps = (dec.rendered - lastRendered) / dt
                val arrivedFps = (arrivedFrames - lastArrived) / dt
                // v0.3.14: what the link actually delivered over this window.
                // Only meaningful when the PC was pushing at full rate - a
                // still desktop sends heartbeats and measures almost nothing -
                // so the peak is only recorded while the arrival rate keeps
                // up with the rate we asked for.
                val arriveKbps = ((arriveBytes - lastArriveBytes) * 8.0 / (dt * 1000)).toInt()
                lastAt = now
                lastRendered = dec.rendered
                lastArrived = arrivedFrames
                lastArriveBytes = arriveBytes
                // Was the link actually being pushed this window? Only then
                // does a low write cost mean "there is spare capacity" rather
                // than "there was nothing to send". A still desktop answers
                // with heartbeats (0.1 Mbit/s against a 3 Mbit/s budget) and
                // would otherwise teach us that the link carries 0.1 Mbit/s.
                // Simple content never fills the budget either - and it does
                // not need to: the climb only matters when the encoder is
                // actually short of bits.
                val pushing = arriveKbps >= tunedKbps * 85 / 100
                if (pushing) {
                    peakArriveKbps = maxOf(peakArriveKbps, arriveKbps)
                }
                val cap = capKbps
                // Frame loss over the last second, measured on the UDP path.
                val loss = if (videoOverUdp) lossPermille / 1000f else 0f
                // v0.3.13: on TCP there is no loss to measure - every frame
                // eventually arrives - so the host's measured write cost is
                // what tells us whether the link is keeping up. Zero on the
                // UDP path, where the loss branches below do the job.
                val writeMs = if (videoOverUdp) 0 else serverSendMs
                // A healthy socket absorbs one frame per frame interval, so
                // the millisecond number only means something next to the
                // frame rate: 16 ms is perfect at 60 fps and sloppy at 15.
                // Everything above one interval is queueing, and queueing is
                // precisely the delay the user feels as "not responsive".
                val frameMs = if (serverFps > 0) 1000 / serverFps else 16
                val lightMs = maxOf(60, frameMs * 2)
                val heavyMs = maxOf(200, frameMs * 6)
                val calmMs = maxOf(30, frameMs * 3 / 2)
                // An idle desktop still gets one heartbeat frame a second, so
                // "starved" must mean far less than that: a 1 fps screen must
                // not be mistaken for a saturated link and lose its bitrate.
                val starved = videoOverUdp && arrivedFps < 0.4f
                if (starved) {
                    if (starvedSince == 0L) starvedSince = now
                } else {
                    starvedSince = 0L
                }
                val starvedFor = if (starvedSince == 0L) 0L else now - starvedSince
                // 视频真实的像素规模，两处都要用：帧率阶梯算 bit/像素，
                // 静止时的爬升上限也算它（v0.3.40 提到这里）。
                val laneW = (if (videoWidth > 0) videoWidth else request.width).coerceAtLeast(1)
                val laneH = (if (videoHeight > 0) videoHeight else request.height).coerceAtLeast(1)
                /** 0.083 bit/像素对应的码率：桌面文字刚读得清的那条线。 */
                val bppFloorKbps = ((laneW.toLong() * laneH * tunedFps) / 12 / 1000)
                    .toInt().coerceIn(3_000, 30_000)
                var want = tunedKbps
                var why = ""
                // v0.3.16: may this window's reading cut the budget?
                // See [CUT_COOLDOWN_MS] - one stall used to be punished by
                // every following window because the host's send_ms is a
                // two-second average that outlives the stall it measured.
                val cooling = now - maxOf(lastKbpsCutAt, lastHostCutAt) < CUT_COOLDOWN_MS
                val mayCut = !cooling || writeMs >= heavyMs * 2
                /** Holding: too costly to be "clean", not allowed to cut. */
                var hold = false
                // v0.3.43: 电脑那边已经为同一次卡顿砍过了（MSG_RATE 里那
                // 个措手不及的降档），这边再乘 0.7 就是 0.49 倍——一次两秒
                // 的卡顿把画质砍掉两档，然后要爬半分钟才回来。同一次拥塞
                // 只该砍一刀，谁先看见谁砍。
                val hostJustCut = now - lastHostCutAt in 0..4_999
                when {
                    // --- TCP congestion (v0.3.13) --------------------------
                    // A write costing several frame intervals means the PC's
                    // socket is full and everything behind that frame is
                    // queueing: the delay is already visible. Cut hard and
                    // fast - this is the equivalent of "heavy loss" on UDP.
                    writeMs >= heavyMs && mayCut && !hostJustCut -> {
                        want = tunedKbps * 7 / 10
                        why = "write ${writeMs}ms"
                        lastKbpsCutAt = now
                        // 记下出事的那一档：接下来 45 秒不许爬回这里。
                        stallWallKbps = tunedKbps
                        stallWallUntil = now + STALL_WALL_MS
                    }
                    writeMs >= heavyMs && mayCut -> {
                        why = "write ${writeMs}ms, PC already cut"
                        hold = true
                    }
                    // Mild queueing: the buffer is filling but has not spilled
                    // into the frame pacing yet. Trim it before it does.
                    writeMs >= lightMs && mayCut -> {
                        want = tunedKbps * 85 / 100
                        why = "write ${writeMs}ms"
                        lastKbpsCutAt = now
                    }
                    // Expensive writes while the last cut is still cooling.
                    // The number may describe a stall that is already over,
                    // so keep the budget and let the frame-rate ladder decide
                    // below - halving the frames buys the same sharpness for
                    // free, a bitrate cut does not.
                    writeMs >= lightMs -> {
                        why = "cooling after a cut, write ${writeMs}ms"
                        hold = true
                    }
                    // Nothing gets through at all: the link is saturated.
                    starvedFor >= 4000L -> {
                        want = tunedKbps * 3 / 4
                        why = "no frames for ${starvedFor / 1000}s"
                    }
                    loss > 0.08f -> {
                        want = tunedKbps * 62 / 100
                        why = "heavy loss"
                    }
                    loss > 0.03f -> {
                        want = tunedKbps * 78 / 100
                        why = "moderate loss"
                    }
                    loss > 0.012f -> {
                        want = tunedKbps * 90 / 100
                        why = "light loss"
                    }
                    loss <= 0.005f -> {
                        // 静止画面既不证明链路有余量，也不证明没有。旧逻辑
                        // 把它当成后者（只有 pushing 才算"干净"），于是每次
                        // 降码率都发生在一次拖动里，拖动一停桌面静止，码率
                        // 就再也爬不回来——用户看到的就是"一直糊"。
                        //
                        // v0.3.40：判据换成 PC 报告的每帧发送耗时。静止时
                        // 心跳帧很小，send_ms 健康并不能说明链路扛得住高码率，
                        // 所以静止只探到 [bppFloorKbps]（"看得清"那条线），
                        // 有真实推流样本时才按实测容量的 1.5 倍继续往上。
                        //
                        // v0.3.14 的一次性棘轮问题仍然靠 else 清零来防：任何
                        // 不健康的窗口都会把 streak 打断。
                        if (writeMs < calmMs) {
                            cleanStreak++
                        } else {
                            cleanStreak = 0
                        }
                        // Never ask for more than the link has already been
                        // seen to carry while it was actually pushing frames.
                        var climbCeiling = if (pushing && peakArriveKbps > 0) {
                            minOf(cap, maxOf(peakArriveKbps * 3 / 2, bppFloorKbps))
                        } else {
                            minOf(cap, bppFloorKbps)
                        }
                        // v0.3.43: 刚在某一档上卡死过，45 秒内别爬回那一档。
                        // 卡顿是瞬时事件，不能永久压低码率；但十秒就爬回同一
                        // 堵墙，就是"糊—卡—砍—爬"无限循环。
                        if (stallWallKbps > 0 && now < stallWallUntil) {
                            climbCeiling = minOf(
                                climbCeiling,
                                maxOf(1_500, stallWallKbps * 88 / 100),
                            )
                        }
                        if (cleanStreak >= 2 && now - lastCutAt >= 6000 &&
                            now - lastClimbAt >= CLIMB_COOLDOWN_MS && tunedKbps < climbCeiling &&
                            !awaitingIdr
                        ) {
                            // v0.3.42: 爬升提速。旧规则每爬一步就把 lastCutAt
                            // 也推到当下，于是两步之间被 6 秒冷却卡住——4.6 到
                            // 25 Mbit/s 要走七步，四十多秒才到顶，用户感受到的
                            // 就是"网络明明很好，画质一直在慢慢渗"。现在爬升
                            // 有自己的一档冷却（2 秒），步长按离上限的距离给：
                            // 差得远就翻倍，快到了就补齐差距。
                            val step = if (tunedKbps * 2 <= climbCeiling) {
                                tunedKbps
                            } else {
                                (climbCeiling - tunedKbps) / 2
                            }
                            want = minOf(tunedKbps + maxOf(600, step), climbCeiling)
                            why = "clean"
                            // One step per quiet period: leaving the streak
                            // alone let every following window climb again two
                            // seconds later.
                            cleanStreak = 0
                            lastClimbAt = now
                        }
                    }
                    else -> cleanStreak = 0
                }
                if (why.isNotEmpty() && why != "clean") cleanStreak = 0
                // coerceIn() throws when the user's own ceiling sits below the
                // floor, so clamp the floor too.
                want = want.coerceIn(minOf(1_500, cap), cap)

                // --- frame-rate ladder (v0.3.10) --------------------------
                // What this link is short of is bandwidth, and the frame rate
                // does not spend a single extra bit of it: it decides how many
                // bits each picture gets. 1080x1728 at 60 fps on a 5 Mbit/s
                // WiFi is 0.04 bit per pixel - blocky however clean the link
                // is; the *same* 5 Mbit/s at 30 fps is 0.09 and reads like a
                // desktop. v0.3.9 could only cut the bitrate, so a link that
                // could not fill 60 frames ended up with a mushy picture at
                // 1600 kbit/s. Now the budget decides the frame rate first,
                // and the rate only moves when the frame rate is already
                // where it belongs.
                var wantFpsNow = tunedFps
                // laneW/laneH 已在上面按同一判据算好（视频真实尺寸）。
                if (now - lastFpsStepAt >= 8_000) {
                    val pixels = laneW.toLong() * laneH
                    val bpp = want * 1000.0 / (pixels * tunedFps)
                    wantFpsNow = when {
                        bpp < 0.05 && tunedFps > 30 -> maxOf(30, tunedFps / 2)
                        bpp > 0.12 && tunedFps < wantFps -> minOf(wantFps, tunedFps * 2)
                        else -> tunedFps
                    }
                    // v0.3.16: halving the frame rate is the *cheap* half of
                    // this decision - the same budget now covers half as many
                    // pictures, so each one gets twice the bits and twice the
                    // sharpness, while the link carries exactly the same load.
                    // Cutting the budget in the same breath (3000 -> 1785
                    // alongside 60 -> 30, as seen on 2026-11-26) threw that
                    // away: the viewer got half the frames and the same mush.
                    // So when the ladder steps down, undo this window's
                    // bitrate cut and let the next window judge the link.
                    if (wantFpsNow < tunedFps) {
                        want = maxOf(want, minOf(capKbpsAt(wantFpsNow), tunedKbps))
                    }
                }

                // Ignore noise: a 5% nudge is not worth an encoder retune -
                // but a frame-rate step always is, even when the budget did
                // not move (that is the whole point of the ladder).
                // Ignore noise when climbing: a 5% nudge is not worth an
                // encoder retune. But a cut must always go through, even a
                // small one, or a link sitting just above the noise floor
                // would never be trimmed at the low end of the range.
                val kbpsMoved = if (want < tunedKbps) {
                    want < tunedKbps * 98 / 100
                } else {
                    want - tunedKbps >= maxOf(200, tunedKbps / 20)
                }
                if (wantFpsNow == tunedFps && (why.isEmpty() || !kbpsMoved)) {
                    // A hold changes nothing, but it is the only line that
                    // explains a picture about to freeze while the last cut
                    // is still cooling.
                    if (hold) {
                        DiagLog.w(TAG, "rate control: holding $tunedKbps kbit/s at $tunedFps fps ($why)")
                    }
                    continue
                }

                if (kbpsMoved) tunedKbps = want
                if (wantFpsNow != tunedFps) {
                    DiagLog.w(
                        TAG,
                        "frame pacing: ${tunedFps} fps -> $wantFpsNow fps at " +
                            "$tunedKbps kbit/s (" +
                            String.format(
                                java.util.Locale.US,
                                "%.3f",
                                tunedKbps * 1000.0 / (laneW.toLong() * laneH * wantFpsNow),
                            ) + " bit per pixel)",
                    )
                    tunedFps = wantFpsNow
                    lastFpsStepAt = now
                }
                everTuned = true
                // A hold is not a cut: bumping lastCutAt here would push the
                // next climb six seconds further out for no reason.
                if (!hold && why != "clean") {
                    lastCutAt = now
                    starvedSince = 0L
                }
                DiagLog.w(
                    TAG,
                    "rate control: drew ${renderedFps.toInt()} fps, arriving ${arrivedFps.toInt()} fps, " +
                        "write ${serverSendMs}ms, loss ${lossPermille / 10}% ($why); " +
                        "asking the PC for $tunedKbps kbit/s at $tunedFps fps " +
                        "(cap $cap, arrived $arriveKbps, peak $peakArriveKbps, PC said $serverKbps)",
                )
                sendTune(tunedFps, tunedKbps)
            }
            }.onFailure { DiagLog.e(TAG, "rate-control crashed", it) }
        }

        readLoop@ while (!closed) {
            val type = input.readUnsignedByte()
            val length = input.readInt()
            if (length < 0 || length > 64 * 1024 * 1024) throw IOException("bad message length $length")
            statBytes += length + 5
            when (type) {
                Protocol.MSG_VIDEO -> {
                    // The PC only sends video once it has settled the display
                    // and the encoder, so this is the moment the link starts
                    // being expected to deliver a picture every second.
                    if (!videoTimeoutArmed) {
                        videoTimeoutArmed = true
                        s.soTimeout = STREAM_READ_TIMEOUT_MS
                    }
                    // UDP video is the only path for a UDP-capable session;
                    // TCP frames are only sent to legacy viewers and USB.
                    if (!videoOverUdp) {
                        val pts = input.readLong()
                        val data = ByteArray(length - 8)
                        input.readFully(data)
                        // v0.3.43: 积压处置。缓冲里已经堆了超过
                        // [BACKLOG_LIMIT_MS] 的字节，说明这些帧都是"过去"，
                        // 再解码只是把历史播一遍。丢掉，等新的关键帧。
                        val buffered = runCatching { input.available() }.getOrDefault(0)
                        val rate = tunedKbps.coerceAtLeast(1_500)
                        val backlogMs = if (buffered > 0) {
                            (buffered.toLong() * 8_000L / rate).toInt()
                        } else {
                            0
                        }
                        val nowMs = SystemClock.elapsedRealtime()
                        if (backlogMs > BACKLOG_LIMIT_MS && !awaitingIdr) {
                            awaitingIdr = true
                            awaitingIdrSince = nowMs
                            backlogDropFrames = 0
                            DiagLog.w(
                                TAG,
                                "link is ${backlogMs}ms behind: dropping frames and " +
                                    "waiting for a keyframe instead of replaying them",
                            )
                            requestKeyframe(urgent = true)
                        }
                        var feed = true
                        if (awaitingIdr) {
                            // 只在关键帧上恢复：丢掉 P 帧会让参考链断掉，画面
                            // 花到下一个 GOP。超过 3 秒还等不到（PC 那边可能
                            // 正忙）就先去试着喂，否则宁可黑屏也不动的代价更大。
                            val recovery = nowMs - awaitingIdrSince > 3_000
                            if (isKeyframe(data)) {
                                val waited = nowMs - awaitingIdrSince
                                awaitingIdr = false
                                if (backlogDropFrames > 0) {
                                    DiagLog.w(
                                        TAG,
                                        "caught up on a keyframe after dropping " +
                                            "$backlogDropFrames frames, waited " +
                                            "${waited}ms for the IDR",
                                    )
                                }
                            } else if (recovery) {
                                awaitingIdr = false
                            } else {
                                backlogDropFrames++
                                feed = false
                            }
                        }
                        if (feed) {
                            // v0.3.14: capacity sample for the rate controller.
                            // Transport overhead is deliberately excluded - this
                            // is the payload the link managed to deliver. 丢掉的
                            // 积压帧不计入：它们是几秒前就该到的字节，一次性
                            // 排空会让控制器误以为链路能跑好几倍。
                            arriveBytes += data.size
                            onVideo(data, pts)
                        }
                    } else {
                        input.skipFully(length)
                    }
                }
                Protocol.MSG_RESIZE -> {
                    val w = input.readUnsignedShort()
                    val h = input.readUnsignedShort()
                    input.skipFully(length - 4)
                    // A resize with the same geometry carries no new
                    // information. Dropping the decoder for it used to
                    // happen on every PC-side encoder rebuild, and the fresh
                    // decoder immediately asked for a keyframe, which made
                    // the PC rebuild again - an endless stutter loop.
                    if (w != videoWidth || h != videoHeight) {
                        dropDecoder()
                        setVideoSize(w, h)
                    }
                }
                Protocol.MSG_CURSOR -> readCursor(input, length)
                Protocol.MSG_BYE -> {
                    // 主机主动结束：正常收尾，hostSaidBye 让界面回主页而不是
                    // 两秒后自动重连（v0.3.37 / v0.6.5）。
                    var reason = -1
                    if (length > 0) {
                        reason = input.readUnsignedByte()
                        if (length > 1) input.skipFully(length - 1)
                    }
                    if (reason == Protocol.BYE_TAKEN_OVER) hostTakenOver = true
                    hostSaidBye = true
                    DiagLog.i(TAG, "PC ended the session (MSG_BYE, reason=$reason)")
                    break@readLoop
                }
                Protocol.MSG_RATE -> {
                    // The PC tells us what the encoder is really doing. This
                    // is the controller's ground truth: without it a session
                    // where the two sides disagree about the current rate
                    // oscillates between congestion and a 1.6 Mbit/s picture.
                    if (length >= 6) {
                        val fps = input.readUnsignedShort()
                        val kbps = input.readInt()
                        // v0.3.13 appends the measured write cost. Reading it
                        // is optional, which keeps the wire format at v6: an
                        // older viewer stops after six bytes and skips the
                        // rest, exactly as it always skipped trailing bytes.
                        val withCost = length >= 8
                        val sendMs = if (withCost) input.readUnsignedShort() else 0
                        val consumed = if (withCost) 8 else 6
                        if (length > consumed) input.skipFully(length - consumed)
                        serverFps = fps
                        serverKbps = kbps
                        serverSendMs = sendMs
                        // The host applies an emergency cut of its own when a
                        // write comes close to the 1 s timeout. Follow it
                        // rather than fight it: asking for more would only
                        // make the next report worse.
                        if (kbps > 0 && kbps < tunedKbps * 9 / 10) {
                            tunedKbps = kbps
                            lastHostCutAt = SystemClock.elapsedRealtime()
                        } else if (!everTuned) {
                            // v0.3.40：握手可以发 0（"自动"），这时本地的
                            // 开场估计只是猜测——PC 按它自己的默认值/分辨率
                            // 算出来的才是事实。第一份 MSG_RATE 就把两边对齐，
                            // 否则控制器会一直拿一个错的数字算 bit/像素。
                            tunedKbps = minOf(capKbps, kbps)
                            if (fps in 5..120) tunedFps = fps
                        }
                        DiagLog.i(TAG, "PC is streaming $fps fps, $kbps kbit/s, write ${sendMs}ms")
                    } else {
                        input.skipFully(length)
                    }
                }
                Protocol.MSG_CLIPBOARD -> {
                    val bytes = ByteArray(length)
                    input.readFully(bytes)
                    listener.onClipboard(String(bytes, Charsets.UTF_8))
                }
                Protocol.MSG_FILE_BEGIN -> readFileBegin(input, length)
                Protocol.MSG_FILE_DATA -> {
                    val id = input.readInt()
                    val data = ByteArray(length - 4)
                    input.readFully(data)
                    incoming[id]?.let { sink ->
                        if (!sink.write(data)) {
                            incoming.remove(id)
                            listener.onTransfer(sink.transfer.copy(state = TransferState.FAILED))
                        } else if (sink.shouldReport()) {
                            listener.onTransfer(sink.transfer)
                        }
                    }
                }
                Protocol.MSG_FILE_END -> {
                    val id = input.readInt()
                    val ok = input.readUnsignedByte() == 0
                    input.skipFully(length - 5)
                    incoming.remove(id)?.let { sink ->
                        val saved = if (ok) sink.finish() else { sink.abort(); false }
                        listener.onTransfer(sink.transfer.copy(state = if (saved) TransferState.DONE else TransferState.FAILED))
                    }
                }
                Protocol.MSG_HOST_ADDRS -> readHostAddrs(input, length)
                else -> input.skipFully(length)
            }
            reportStats()
        }
    }

    /**
     * MSG_HOST_ADDRS: the PC's name plus every address it answers on. The byte
     * layout lives in [HostReport] so it can be tested without a socket.
     */
    private fun readHostAddrs(input: DataInputStream, length: Int) {
        val payload = ByteArray(length)
        input.readFully(payload)
        val report = HostReport.parse(payload) ?: return
        remoteName = report.name
        remoteAddrs = report.addresses
        DiagLog.i(TAG, "PC reports name \"${report.name}\" and ${report.addresses.size} address(es)")
        listener.onHostAddrs(report.name, report.addresses)
    }

    /** Receives RS-protected video over UDP and feeds reassembled frames to
     *  [onVideo]. UDP is the video path (Sunshine-style): losses are repaired
     *  by the Reed-Solomon parity shards.
     *
     *  v0.3.9: if not a single datagram arrives, the path cannot carry UDP at
     *  all (mobile data behind a UDP-blocking NAT, a strict IPv6 firewall —
     *  the "外网 IPv6 连不上" black screen). Rather than dying after 10 s, the
     *  session switches to TCP video and keeps working. */
    private fun receiveVideoUdp(udp: DatagramSocket) {
        val buf = ByteArray(65536)
        val pkt = DatagramPacket(buf, buf.size)
        val asm = VideoAssembler()
        // The PC sends a heartbeat datagram every 500ms while UDP video is
        // on, so silence is meaningful: 3s after traffic stopped means the
        // link died (close TCP and let the normal disconnect path run); 4s
        // with no datagram at all means UDP never worked here (use TCP).
        var lastPacket = SystemClock.elapsedRealtime()
        var everGot = false
        var winStart = lastPacket
        var winFrames = 0
        /** Cumulative loss already accounted for, so windows get deltas. */
        var lostMark = 0
        var lossLost = 0
        var lossDelivered = 0
        var lossAt = lastPacket
        /** Reassembly faults: summarised once a second, never per datagram. */
        var faults = 0
        var faultAt = 0L
        try {
            udp.soTimeout = 500
        } catch (_: Exception) {
        }
        videoOverUdp = true
        while (!closed) {
            val silent = SystemClock.elapsedRealtime() - lastPacket
            if (!everGot && silent >= 4000) {
                DiagLog.w(TAG, "not one UDP video datagram arrived in ${silent / 1000}s; switching this session to TCP video")
                videoOverUdp = false
                sendUdpVideoOff()
                requestKeyframe(true)
                runCatching { udp.close() }
                return
            }
            if (everGot && silent > 3000) {
                DiagLog.w(TAG, "no UDP video for ${silent / 1000}s; video link is dead, ending the session")
                runCatching { socket?.close() } // TCP reader fails -> onClosed
                return
            }
            try {
                udp.receive(pkt)
            } catch (e: java.net.SocketTimeoutException) {
                continue
            } catch (e: Exception) {
                // A socket closed by the hand-off (or by close()) must end
                // this loop: receive() on a closed socket throws at once, and
                // retrying it spins a core at 100%.
                if (closed || !videoOverUdp) return
                continue
            }
            lastPacket = SystemClock.elapsedRealtime()
            everGot = true
            statBytes += pkt.length
            // Reassembly or a bad frame must never take the thread (and with
            // it the whole app) down: log and keep going.
            val frame = try {
                asm.feed(buf, pkt.offset, pkt.length)
            } catch (e: Exception) {
                faults++
                val nowFault = SystemClock.elapsedRealtime()
                if (nowFault - faultAt >= 1000) {
                    DiagLog.w(TAG, "video reassembly failed ($faults in the last second)", e)
                    faultAt = nowFault
                    faults = 0
                }
                null
            }
            if (asm.lostFrames != lostMark) {
                lossLost += asm.lostFrames - lostMark
                lostMark = asm.lostFrames
            }
            if (frame != null) {
                winFrames++
                lossDelivered++
                try {
                    onVideo(frame, System.nanoTime() / 1000)
                } catch (e: Exception) {
                    DiagLog.w(TAG, "video feed failed", e)
                }
            } else if (asm.dropped) {
                // Frames beyond the parity shards' reach were dropped.
                //
                // v0.3.10: this no longer begs for a keyframe by reflex. The
                // PC now encodes at a constant frame rate, so its one-second
                // GOP arrives on a wall clock and repairs the reference by
                // itself - while every keyframe request used to cost up to
                // 2.6s of *no video at all* (the old burst sent only the IDR),
                // which is what turned a little packet loss into a frozen,
                // mosaic screen. Only a stream that has actually stopped
                // delivering frames is worth interrupting.
                asm.dropped = false
                val nowK = SystemClock.elapsedRealtime()
                if (nowK - lastVideoArrivalAt > 800) requestKeyframe()
            }
            val now2 = SystemClock.elapsedRealtime()
            if (now2 - lossAt >= 1000) {
                val total = lossDelivered + lossLost
                lossPermille = if (total >= 5) lossLost * 1000 / total else 0
                lossAt = now2
                lossDelivered = 0
                lossLost = 0
            }
            if (now2 - winStart >= 5000) {
                val busy = busyFrames
                busyFrames = 0
                val dec = synchronized(decoderLock) { decoder }
                DiagLog.i(
                    TAG,
                    "UDP video: $winFrames frames to decoder, $busy skipped busy, ${asm.lostFrames} frames lost, " +
                        "${asm.recovered} repaired by RS, ${asm.stale} stale datagrams in 5s; " +
                        "decoder fed ${dec?.fed ?: 0} rendered " +
                        "${dec?.rendered ?: 0} (variant $decoderVariant on $decoderName)",
                )
                winStart = now2
                winFrames = 0
            }
            reportStats()
        }
    }

    /**
     * DataInputStream.skipBytes only skips what's already arrived and may
     * return silently short — one short skip desyncs every later message
     * (symptom: video freezes on the first frame while the link stays up).
     * Read and discard exactly [n] bytes instead.
     */
    private fun DataInputStream.skipFully(n: Int) {
        var left = n
        val junk = ByteArray(8192)
        while (left > 0) {
            val got = read(junk, 0, minOf(left, junk.size))
            if (got < 0) throw EOFException("unexpected end of stream while skipping")
            left -= got
        }
    }

    private fun readFileBegin(input: DataInputStream, length: Int) {
        val id = input.readInt()
        val size = input.readLong()
        val nameLen = input.readUnsignedShort()
        val nameBytes = ByteArray(nameLen)
        input.readFully(nameBytes)
        input.skipFully(length - 14 - nameLen)
        val name = String(nameBytes, Charsets.UTF_8)
        val sink = files.create(id, name, size)
        if (sink == null) {
            listener.onTransfer(Transfer(id, name, incoming = true, size = size, done = 0, state = TransferState.FAILED))
            return
        }
        incoming[id] = sink
        listener.onTransfer(sink.transfer)
    }

    private fun readCursor(input: DataInputStream, length: Int) {
        val flags = input.readUnsignedByte()
        val x = input.readFloat()
        val y = input.readFloat()
        val sourceWidth = input.readUnsignedShort()
        var consumed = 11
        var image: CursorImage? = null
        var shape = 0
        if (flags and Protocol.CURSOR_FLAG_IMAGE != 0) {
            val w = input.readUnsignedShort()
            val h = input.readUnsignedShort()
            val hotX = input.readUnsignedShort()
            val hotY = input.readUnsignedShort()
            val bytes = 8 + w * h * 4
            // 尺寸上限：光标位图不可能超过 512×512。不设限的话，一个坏包就
            // 能让 `ByteArray(w * h * 4)` 直接申请上 GB 内存然后 OOM —— 这是
            // 唯一一处"对端说多大就分配多大"的地方（v0.8.1）。
            if (w in 1..512 && h in 1..512 && consumed + bytes <= length) {
                val pixels = ByteArray(w * h * 4)
                input.readFully(pixels)
                consumed += bytes
                // Host sends premultiplied RGBA, which is ARGB_8888's memory layout.
                val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
                bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(pixels))
                image = CursorImage(bitmap, hotX, hotY)
            } else {
                android.util.Log.w(TAG, "丢弃异常的指针位图 ${w}x$h（报文 $length 字节）")
                input.skipFully((length - consumed).coerceAtLeast(0))
                return
            }
        }
        // The shape id is the last byte, so a viewer that does not know the
        // flag still lands here with exactly the bytes it expects (v0.3.34).
        if (flags and Protocol.CURSOR_FLAG_SHAPE != 0 && consumed < length) {
            shape = input.readUnsignedByte()
            consumed += 1
        }
        // 指针在隔壁屏时主机再跟一个方向字节（v0.8.0）。不认这一位的旧版本
        // 读到这里就 skipFully 剩余长度，行为与之前一致。
        var away = 0
        if (flags and Protocol.CURSOR_FLAG_AWAY != 0 && consumed < length) {
            away = input.readUnsignedByte()
            consumed += 1
        }
        input.skipFully((length - consumed).coerceAtLeast(0))
        listener.onCursor(
            flags and Protocol.CURSOR_FLAG_VISIBLE != 0,
            flags and Protocol.CURSOR_FLAG_DRAGGING != 0,
            x,
            y,
            sourceWidth,
            shape,
            image,
            away,
        )
    }

    private fun setVideoSize(w: Int, h: Int) {
        videoWidth = w
        videoHeight = h
        listener.onVideoSize(w, h)
    }

    /** Tears the decoder down; the next frame reconfigures it from SPS/PPS. */
    private fun dropDecoder() {
        synchronized(decoderLock) {
            decoder?.release()
            decoder = null
        }
    }

    /**
     * True for the platform AVC decoders (ccodec/OMX "google" wrappers): they
     * decode on the CPU and cannot honour realtime, so low-latency config
     * makes them throw frames away.
     */
    private fun isSoftwareCodec(name: String?): Boolean {
        val n = name?.lowercase() ?: return true
        return n.contains("android") || n.contains("google") || n.contains(".sw.")
    }

    /** MediaTek's AVC decoder wedges on realtime priority (see [VideoDecoder]). */
    private fun isMediaTek(name: String?): Boolean {
        val n = name?.lowercase() ?: return false
        return n.contains("mtk") || n.contains("mediatek")
    }

    /**
     * Moves to the next AVC decoder on the device. Returns false (and keeps
     * the current one) when no alternative exists.
     */
    private fun switchCodec(): Boolean {
        val names = DecoderLimits.candidatesFor(streamMime)
        val current = decoderName
        val idx = names.indexOf(current)
        val next = if (idx >= 0) names.getOrNull(idx + 1) else null
            ?: names.firstOrNull { it != current }
        if (next == null || next == current) {
            DiagLog.w(TAG, "no alternative AVC decoder to fall back to")
            return false
        }
        DiagLog.w(TAG, "switching decoder $current -> $next")
        decoderName = next
        decoderVariant = VideoDecoder.VARIANT_LOW_LATENCY
        return true
    }

    /**
     * 这一帧是不是解码器可以从头开始的关键帧。按当前码流格式区分：
     *  * H.264: IDR 切片 = NAL type 5。
     *  * HEVC:  IDR_W_RADL(19)/IDR_N_LP(20)/CRA(21)，2 字节 NAL 头。
     *  * AV1:   关键帧（sequence header OBU 或 frame_type=KEY 的 frame OBU）。
     *
     * 只扫包头 4 KiB：参数集 / 帧头都在最前面。
     */
    private fun isKeyframe(data: ByteArray): Boolean {
        val head = if (data.size > 4096) data.copyOfRange(0, 4096) else data
        return when (streamMime) {
            MediaFormat.MIMETYPE_VIDEO_HEVC -> VideoDecoder.hasHevcParams(head) ||
                VideoDecoder.nalUnits(head).any { nal ->
                    if (nal.isEmpty()) false
                    else {
                        val t = (nal[0].toInt() and 0x7f) shr 1
                        t == 19 || t == 20 || t == 21
                    }
                }
            MediaFormat.MIMETYPE_VIDEO_AV1 -> VideoDecoder.isAv1KeyFrame(head)
            else -> VideoDecoder.nalUnits(head).any { it.isNotEmpty() && (it[0].toInt() and 0x1f) == 5 }
        }
    }

    private fun onVideo(data: ByteArray, ptsUs: Long) {
        // Any frame is proof of life for the watchdog: it uses this stamp to
        // tell "the PC stopped sending" from "our decoder stopped drawing".
        lastVideoArrivalAt = SystemClock.elapsedRealtime()
        // v0.3.42: 链路排队。ptsUs 是 PC 在"这一帧即将交出"时取的本机单调
        // 时钟，这里取自己的。两台机器没有共同时基，所以绝对值没有意义；
        // 有意义的是它相对**最近最顺的那一帧**多出来的那部分——那正是
        // 堵在网络和接收窗口里的延迟，也正是手上感觉得到的"不跟手"。
        //
        // 为什么不直接给端到端：那需要一次时钟同步（协议改动 + 老客户端
        // 兼容），而排队增量已经足够回答"延迟是不是在涨、涨了多少"。绝对
        // 值由 PC 日志里 scale/encode/send 三段加上本机解码耗时拼出来。
        if (ptsUs > 0) {
            val nowUs = SystemClock.elapsedRealtime() * 1000
            val lag = nowUs - ptsUs
            // v0.3.43: 15 秒滑动基线（见 [lagSlotUs]）。同一秒内的多帧只留
            // 最小值，所以"最顺的一帧"不会被抖动摊平。
            val slot = (nowUs / 3_000_000L).toInt()
            val i = ((slot % LAG_SLOTS) + LAG_SLOTS) % LAG_SLOTS
            if (lagSlotId[i] != slot) {
                lagSlotId[i] = slot
                lagSlotUs[i] = Long.MAX_VALUE
            }
            if (lag < lagSlotUs[i]) lagSlotUs[i] = lag
            var best = Long.MAX_VALUE
            for (k in 0 until LAG_SLOTS) {
                // 过期格子不参与：时间倒退或会话重启后它们会一直挂着旧值。
                if (lagSlotId[k] > slot - LAG_SLOTS && lagSlotUs[k] < best) best = lagSlotUs[k]
            }
            if (best != Long.MAX_VALUE) {
                linkQueueMs = ((lag - best) / 1000).toInt().coerceIn(0, 9_999)
            }
        }
        arrivedFrames++
        // Parameter sets ride on keyframes. H.264 needs SPS/PPS (NAL 7/8) as
        // csd; HEVC needs VPS/SPS/PPS (NAL 32/33/34). AV1 has NO separate
        // parameter sets - its sequence header is an in-band OBU present in
        // every key frame (NVENC repeatSeqHdr=1) - so none of this applies and
        // the decoder must be created without csd. Only the head of an access
        // unit is scanned (parameter sets always precede the slice data).
        val isAv1 = streamMime == MediaFormat.MIMETYPE_VIDEO_AV1
        val isHevc = streamMime == MediaFormat.MIMETYPE_VIDEO_HEVC
        val head = if (data.size > 4096) data.copyOfRange(0, 4096) else data
        val nals = VideoDecoder.nalUnits(head)
        val frameSps: ByteArray?
        val framePps: ByteArray?
        if (isHevc) {
            val real = { b: Byte -> (b.toInt() and 0x7f) shr 1 }
            val vps = nals.firstOrNull { it.isNotEmpty() && real(it[0]) == 32 }
            val sps = nals.firstOrNull { it.isNotEmpty() && real(it[0]) == 33 }
            val pps = nals.firstOrNull { it.isNotEmpty() && real(it[0]) == 34 }
            // Pack VPS+SPS+PPS into one csd-0 buffer (each with a start code).
            frameSps = if (vps != null && sps != null && pps != null) {
                VideoDecoder.withStartCode(vps) + VideoDecoder.withStartCode(sps) + VideoDecoder.withStartCode(pps)
            } else null
            framePps = null
        } else if (!isAv1) {
            frameSps = nals.firstOrNull { it.isNotEmpty() && (it[0].toInt() and 0x1f) == 7 }
            framePps = nals.firstOrNull { it.isNotEmpty() && (it[0].toInt() and 0x1f) == 8 }
        } else {
            // AV1: no SPS/PPS; use the Sequence Header OBU as csd-0 when present.
            frameSps = VideoDecoder.av1SequenceHeader(data)
            framePps = null
        }
        if (frameSps != null && (isAv1 || isHevc || framePps != null)) {
            cachedSps = frameSps
            cachedPps = framePps
        }
        // The create-or-reuse step is serialized: TCP fallback and UDP feed
        // frames from two threads, and both can arrive with decoder == null.
        // Two decoders on one surface (or one leaking) wedges the stream, so
        // the check and the build happen under the same lock. decode() runs
        // outside it: it never blocks, and the watchdog must never be starved
        // out of the decoder reference.
        var dec: VideoDecoder? = null
        var needKeyframe = false
        synchronized(decoderLock) {
            var d = decoder
            if (d == null) {
                val sps = frameSps ?: cachedSps
                val pps = framePps ?: cachedPps
                // H.264 must have SPS+PPS before configure(); HEVC must have
                // VPS+SPS+PPS. AV1 needs neither (in-band sequence header), so
                // build the decoder immediately with null parameter sets.
                val paramsReady = isAv1 || (sps != null && (isHevc || pps != null))
                if (!paramsReady) {
                    needKeyframe = true
                } else {
                    // Software decoders are never configured for low latency:
                    // in that mode CCodec is allowed to discard output frames
                    // to keep up, and the discarded frames are references -
                    // the picture falls apart (garbled blocks) far worse than
                    // the slightly higher latency costs.
                    //
                    // MediaTek's hardware decoder (c2.mtk.avc.decoder) has a
                    // documented habit of eating ~20 frames and then accepting
                    // no input and emitting no output forever when its thread
                    // is pinned to realtime priority. Start it without that
                    // key: the watchdog can still promote it if it lags.
                    val variant = when {
                        isSoftwareCodec(decoderName) -> VideoDecoder.VARIANT_PLAIN
                        isMediaTek(decoderName) && decoderVariant > VideoDecoder.VARIANT_LOW_LATENCY_ONLY ->
                            VideoDecoder.VARIANT_LOW_LATENCY_ONLY
                        else -> decoderVariant
                    }
                    // HEVC params are already start-code-prefixed when packed
                    // above; H.264 needs the prefix added; AV1 sequence header
                    // OBU is passed verbatim (no start code).
                    val csd0 = if (isAv1) sps
                        else if (isHevc) sps
                        else sps?.let { VideoDecoder.withStartCode(it) }
                    val csd1 = if (isAv1 || isHevc) null
                        else pps?.let { VideoDecoder.withStartCode(it) }
                    DiagLog.i(
                        TAG,
                        "creating decoder ${videoWidth}x$videoHeight ($decoderName, " +
                            "mime $streamMime, params " +
                            "${if (isAv1) "in-band" else if (frameSps != null) "in-band" else "cached"}, variant $variant)",
                    )
                    try {
                        d = VideoDecoder(
                            decoderName, surface, videoWidth, videoHeight,
                            csd0, csd1,
                            variant, streamMime,
                        )
                        decoder = d
                    } catch (e: Exception) {
                        DiagLog.w(TAG, "decoder rejected the stream; asking for a keyframe", e)
                        // The cached parameter sets themselves may be the problem.
                        if (frameSps == null) {
                            cachedSps = null
                            cachedPps = null
                        }
                        needKeyframe = true
                        d = null
                    }
                }
            }
            dec = d
        }
        val d = dec
        if (needKeyframe || d == null) {
            requestKeyframe()
            return
        }
        val result = try {
            d.decode(data, ptsUs)
        } catch (e: Exception) {
            // Anything the codec thread observed (CodecException, a cancelled
            // dequeue, an oversized access unit) ends the decoder's life.
            DiagLog.w(TAG, "decoder failed, restarting", e)
            dropDecoder()
            return
        }
        when (result) {
            // A busy decoder is lagging or wedged, not broken: don't ask for
            // keyframes on every frame - that only floods it with bigger
            // IDRs. The watchdog decides between rebuild and TCP fallback.
            DecodeResult.BUSY -> {
                busyFrames++
                busyStreak++
                if (busyStreak == 20) {
                    // About a second of nothing but drops: the codec stopped
                    // consuming. One keyframe gets us back to a clean picture
                    // whether it recovers on its own or gets rebuilt.
                    DiagLog.w(TAG, "decoder pipeline full for 20 frames; asking for a keyframe")
                    requestKeyframe()
                }
                return
            }
            // v0.3.11: the queue was flushed and only an IDR can be taken now.
            // The host's one-second GOP delivers one by itself; asking just
            // shortens the freeze (and the call is throttled, so a burst of
            // drops cannot turn into a flood of IDR requests).
            DecodeResult.DROPPED -> {
                busyStreak = 0
                requestKeyframe()
                return
            }
            DecodeResult.QUEUED -> {
                busyStreak = 0
                statFrames++
                if (!sawFrame) {
                    sawFrame = true
                    DiagLog.i(TAG, "first access unit queued (ask=${wantFps} fps)")
                    listener.onFirstFrame()
                }
            }
        }
    }

    private fun reportStats() {
        val now = SystemClock.elapsedRealtime()
        val elapsed = now - statSince
        if (elapsed < 1000) return
        listener.onStats(
            statFrames * 1000f / elapsed,
            statBytes * 8f / elapsed / 1000f,
            linkQueueMs,
            serverSendMs,
        )
        statFrames = 0
        statBytes = 0
        statSince = now
    }

    /**
     * Reassembles RS-protected UDP video frames. Each frame is split into
     * blocks of at most 128 data shards plus ~25% parity shards; any parity
     * losses per block are repaired by [ReedSolomon]. A frame with losses
     * beyond that is dropped and [dropped] set so the caller requests a
     * keyframe.
     */
    private class VideoAssembler {
        private var frameId = 0
        private var total = 0
        private var blocks: HashMap<Int, Block>? = null

        /** Set when frames were dropped beyond the parity shards' reach. */
        var dropped = false

        /** Whole frames lost to unrecoverable packet loss. */
        var lostFrames = 0

        /** Blocks repaired by the Reed-Solomon parity shards. */
        var recovered = 0

        /**
         * Datagrams that belonged to a frame older than the one being
         * assembled. WiFi reorders freely, and v0.3.8 restarted the assembly
         * on *any* id mismatch — so one late datagram of frame N threw away
         * frame N+1 as well, two frames for one packet, with nothing for the
         * parity shards to repair. That is why the loss counter climbed while
         * `repaired by RS` stayed at 1.
         */
        var stale = 0

        private class Block(val dataCount: Int, val parityCount: Int) {
            val shards = arrayOfNulls<ByteArray>(dataCount + parityCount)
            var haveData = 0
            var haveParity = 0
            val done: Boolean get() = haveData == dataCount
        }

        /** Returns the completed frame, or null while incomplete/dropped. */
        fun feed(pkt: ByteArray, off: Int, len: Int): ByteArray? {
            if (len < 17 || pkt[off] != MAGIC) return null
            val id = be32(pkt, off + 1).toInt()
            val totalLen = be32(pkt, off + 5)
            val dcount = be16(pkt, off + 9).toInt()
            val idx = be16(pkt, off + 11).toInt()
            val pcount = pkt[off + 13].toInt() and 0xff
            val bidx = pkt[off + 14].toInt() and 0xff
            val plen = be16(pkt, off + 15).toInt()
            if (plen != len - 17) return null
            if (id == 0 && dcount == 0) return null // heartbeat
            if (dcount == 0 || dcount > 128 || pcount == 0 || pcount > 32 || totalLen == 0L) return null
            if (id != frameId) {
                if (id < frameId) {
                    // A datagram of an already abandoned frame. Ignoring it
                    // (instead of restarting on it) is what keeps one late
                    // packet from costing the *current* frame too.
                    stale++
                    return null
                }
                // The previous frame never completed: count it lost.
                val old = blocks
                if (old != null && old.values.any { !it.done }) {
                    dropped = true
                    lostFrames++
                }
                frameId = id
                total = totalLen.toInt()
                blocks = HashMap()
            }
            // Late duplicates: a frame completes as soon as its last DATA
            // shard lands, but the host sends the parity shards AFTER the
            // data ones. Those trailing datagrams (one per parity, ~20 per
            // 125 KiB keyframe) used to hit `blocks!!` on a null and throw
            // an NPE per packet — hundreds per second, which blocked this
            // thread and overflowed the socket buffer (visible as heavy
            // mosaic). A frame already delivered simply ignores them.
            val bs = blocks ?: return null
            val b = bs.getOrPut(bidx) { Block(dcount, pcount) }
            if (b.dataCount != dcount || b.parityCount != pcount) return null // malformed
            if (idx < b.shards.size && b.shards[idx] == null) {
                b.shards[idx] = pkt.copyOfRange(off + 17, off + 17 + plen)
                if (idx < dcount) b.haveData++ else b.haveParity++
            }
            if (!b.done && dcount - b.haveData in 1..b.haveParity) {
                // Enough parity shards arrived to repair the block.
                if (ReedSolomon.coder(dcount, pcount).decode(b.shards)) {
                    b.haveData = dcount
                    recovered++
                }
            }
            if (!b.done) return null
            if (bs.values.any { !it.done }) return null
            // Every block complete: concatenate in block order, strip the
            // zero padding the host added to make the shards uniform.
            val out = ByteArray(total)
            var pos = 0
            val lastBlock = bs.keys.maxOrNull() ?: return null
            for (bi in 0..lastBlock) {
                val blk = bs[bi] ?: return null // a block never arrived; wait
                for (i in 0 until blk.dataCount) {
                    val s = blk.shards[i] ?: return null
                    val n = minOf(s.size, total - pos)
                    if (n <= 0) break
                    s.copyInto(out, pos, 0, n)
                    pos += n
                }
            }
            if (pos != total) return null
            blocks = null
            return out
        }

        private fun be16(b: ByteArray, o: Int) =
            (((b[o].toInt() and 0xff) shl 8) or (b[o + 1].toInt() and 0xff)).toShort()

        private fun be32(b: ByteArray, o: Int) =
            ((b[o].toLong() and 0xff) shl 24 or
                ((b[o + 1].toLong() and 0xff) shl 16) or
                ((b[o + 2].toLong() and 0xff) shl 8) or
                (b[o + 3].toLong() and 0xff))
    }

    companion object {
        private const val TAG = "StreamClient"
        private const val MAGIC = 0x56.toByte() // 'V'
        /** How long the last known IP gets before falling back to DNS (v0.3.21). */
        private const val HINT_TIMEOUT_MS = 3_000
        /** Per-address TCP connect timeout when a DNS lookup is needed. */
        private const val CONNECT_TIMEOUT_MS = 5_000
        /** Payload budget per datagram; matches the host's PAYLOAD_MAX. */
        private const val PAYLOAD_MAX = 1400

        /**
         * How long the video socket may deliver nothing at all before the
         * session is declared dead.
         *
         * The PC re-sends the last picture once a second even on a completely
         * idle desktop and publishes its rate report every two seconds, so the
         * longest honest silence is about two seconds - three is already one
         * and a half intervals and can never be a pause.
         *
         * v0.3.14 and earlier left the socket at `soTimeout = 0` after the
         * approval handshake (that value exists so waiting for the user to
         * press "allow" never times out) and never restored it. A host that
         * timed out its own write after one second was therefore invisible
         * here: the reader waited forever, nothing threw, `onClosed` never
         * ran, and the tablet sat on a frozen picture with only "no video
         * arriving" nudges going out to a connection that no longer existed.
         *
         * v0.3.15 restored the timeout at eight seconds, which turned every
         * dead link into an eight-second freeze before the reconnect even
         * started. The host's own write timeout is one second, so by the time
         * we wait eight the connection has been dead for seven of them.
         *
         * v0.3.39: back up to six. The host no longer gives up on a stalled
         * write at one second - it writes blocking and closes the socket only
         * after eight seconds without a single byte leaving (see its
         * `session-watchdog`). That change is what stops the
         * `DECRYPTION_FAILED_OR_BAD_RECORD_MAC` bursts: a retried write used
         * to duplicate ciphertext and the record no longer decrypted. Six
         * seconds now sits between the two: long enough to ride out a WiFi
         * hiccup the host is also riding out, short enough that a tablet
         * carried out of range does not sit frozen for ten.
         */
        private const val STREAM_READ_TIMEOUT_MS = 6_000

        /**
         * 一个字节都收不到多久才算真的断了（v0.3.41）。
         *
         * 6 秒的 soTimeout 只是 [PatientInput] 的轮询间隔，不再是"断线"
         * 判据：超时会被吃掉重试，只有连续沉默超过这个预算才放弃会话。
         * 18 秒刚好落在电脑那边 20 秒看门狗的前面，谁先发现都不会让用户
         * 干等半分钟。
         */
        private const val SILENT_GIVE_UP_MS = 18_000L

        /**
         * The same limit for the stretch before the first picture arrives.
         *
         * Starting a session is not quiet-but-healthy, it is genuinely slow:
         * the PC rotates its physical display to match the tablet (one to
         * three seconds on Windows), probes the hardware encoder, and only
         * then sends a first frame. Judging that gap with [STREAM_READ_TIMEOUT_MS]
         * would reconnect every time the rotation took longer than a heartbeat,
         * and each reconnect would rotate the display again.
         */
        private const val STARTUP_READ_TIMEOUT_MS = 20_000

        /**
         * How long a bitrate cut is allowed to stand unchallenged.
         *
         * The host reports the *average* write cost of the last two seconds,
         * so one 900 ms stall keeps reading "172 ms" for a while after the
         * link has recovered. Without this quiet period the controller cut
         * three times for a single stall - 3000 -> 2100 (host) -> 1785 ->
         * 1517 (here) - and the session spent the rest of its life at 0.027
         * bit per pixel, which is the mushy picture the user calls "卡".
         * A cut now buys eight seconds of immunity; only a reading twice as
         * bad as the heavy threshold may cut again inside that window.
         */
        private const val CUT_COOLDOWN_MS = 8_000L
        /**
         * 两次**上爬**之间至少要隔多久（v0.3.42）。
         *
         * 爬升是良性动作，不需要像砍码率那样等八秒：它只是把预算往上挪一
         * 档，真撑不住下一个窗口就会自己砍回来。取一个窗口（2 秒）的长度，
         * 既能每窗口最多一步，又不会在同一窗口里连跳。
         */
        private const val CLIMB_COOLDOWN_MS = 2_000L

        /**
         * 接收缓冲里堆了多少毫秒的视频就判定"已经落后"，整帧丢弃（v0.3.43）。
         *
         * 250 ms 是"人还感觉不到断、但已经明显不跟手"那条线。低于它时
         * 一点点积压是正常的路由抖动，丢帧反而会制造花屏；高于它就说明
         * TCP 卡过之后在补发历史，播一遍就是白白多几百毫秒延迟。
         *
         * 换算成字节用当前码率（`buffered * 8000 / kbps`），所以 25 Mbit/s
         * 和 4 Mbit/s 下这条线的时间含义一致。
         */
        private const val BACKLOG_LIMIT_MS = 250

        /**
         * 排队基线的滑动窗口格数（每格 3 秒，共 15 秒）。见 [lagSlotUs]。
         */
        private const val LAG_SLOTS = 5

        /**
         * 一次 write 卡死之后，多久之内不许爬回出事的那一档（v0.3.43）。
         *
         * 卡死是链路的瞬时事件，不该永久压低码率；但十秒就爬回同一堵墙
         * 会让"糊—卡—砍—爬"一直锯下去。45 秒足够让链路缓过来，又不会
         * 让用户长期停在一个偏低的档位。
         */
        private const val STALL_WALL_MS = 45_000L

        /**
         * Nothing on screen for this long means the session is beyond saving.
         * Covers the case a read timeout cannot: frames still trickling in but
         * never rendering (a wedged decoder, or the reader stuck on a lock).
         */
        private const val FROZEN_RECONNECT_MS = 20_000
        /**
         * Upper bound on the kernel's TCP receive buffer for the control and
         * video stream. See the note in secureConnect(): this is a latency
         * ceiling, not a throughput setting.
         */
        private const val TCP_RECV_BUFFER = 128 * 1024
        /**
         * How long to wait before rebuilding the UDP input socket after a
         * failed send (v0.3.23). Long enough not to spawn sockets during a
         * congested moment, short enough that one flap does not cost the
         * whole session.
         */
        private const val UDP_RETRY_NS = 5_000_000_000L
    }
}
