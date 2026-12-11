package io.github.hafijbge.secondmonitor

import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Color
import android.graphics.drawable.BitmapDrawable
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.DisplayMetrics
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.Toast
import androidx.core.content.FileProvider
import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.ui.platform.ComposeView
import io.github.hafijbge.secondmonitor.ui.ExtendoTheme
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.concurrent.thread

class StreamActivity : ComponentActivity(), SurfaceHolder.Callback, StreamClient.Listener {
    private lateinit var settings: AppSettings
    private lateinit var root: FrameLayout
    private lateinit var surfaceView: SurfaceView
    /**
     * 和 surfaceView 一样大、一样位置的一层，只装指针。
     *
     * 存在的唯一理由是裁剪：指针贴边时要翻到热点另一侧，翻转后仍会有
     * 一两个像素探出画面，被这一层按视频边缘裁掉才对；直接挂在 root 上
     * 就会被 root 裁，而 root 是整块屏幕，比视频区大 —— 有黑边时指针会
     * 画到黑边上（v0.3.37）。
     */
    private lateinit var cursorLayer: FrameLayout
    private lateinit var cursorView: ImageView
    private lateinit var keyboardView: KeyboardInputView
    private lateinit var input: InputController
    private lateinit var files: FileStore
    private val ui = Handler(Looper.getMainLooper())

    private var client: StreamClient? = null
    /** 当前模式是否已让主机停画烘焙指针（方向 A 触控模式）。 */
    private var cursorHiddenByMode = false
    // Keeps the tablet's WiFi out of power saving while the stream shows;
    // otherwise it dozes between packets and frames and touches arrive late.
    private var wifiLock: WifiManager.WifiLock? = null
    private var surfaceReady = false
    /** True between surfaceDestroyed and the recreated surfaceCreated. */
    private var expectSurface = false
    /** Orientation the surface was created for; a change triggers a reconnect. */
    private var lastOrientation = 0
    /** Screen size the current session was asked for, to spot a real turn. */
    private var connectedSize = 0 to 0
    /** Only the newest scheduled reconnect may run; older ones are dropped. */
    private var reconnectToken = 0
    private var cursorImage: CursorImage? = null
    /** Vector pointer, rebuilt only when the shape or the target size changes. */
    private var vector: CursorVectors.Rendered? = null
    private var vectorKey = -1
    /** Throttle for the pointer diagnostic line (v0.3.28). */
    private var lastCursorLog = ""
    private var lastCursorLogAt = 0L
    /** Throttle for the on-screen pointer readout (v0.3.39). */
    private var lastCursorStateAt = 0L
    /**
     * The same 12x16 arrow the host used to draw into the frames (draw_cursor).
     * A host that sends the pointer as its own channel attaches no image - this
     * keeps the arrow looking exactly as before while moving at the mouse's
     * rate instead of the frame rate (v0.3.24).
     */
    private val arrowCursor: CursorImage by lazy {
        val shape = arrayOf(
            "X...........",
            "XX..........",
            "XOX.........",
            "XOOX........",
            "XOOOX.......",
            "XOOOOX......",
            "XOOOOOX.....",
            "XOOOOOOX....",
            "XOOOOOOOX...",
            "XOOOOOOOOX..",
            "XOOOOOXXXXX.",
            "XOOXOOX.....",
            "XOX.XOOX....",
            "XX..XOOX....",
            "X....XOOX...",
            ".....XXX....",
        )
        val w = shape[0].length
        val h = shape.size
        val bmp = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
        for (y in 0 until h) {
            for (x in 0 until w) {
                when (shape[y][x]) {
                    'X' -> bmp.setPixel(x, y, Color.BLACK)
                    'O' -> bmp.setPixel(x, y, Color.WHITE)
                }
            }
        }
        CursorImage(bmp, 0, 0)
    }
    private var videoWidth = 0
    private var videoHeight = 0
    /** Last screen orientation chosen to match the video (0 = none yet). */

    // Clipboard: last text exchanged with the PC, to avoid echoing it back.
    private var lastClip: String? = null
    private val clipboard by lazy { getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager }
    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener { pushClipboard() }

    /** State the Compose overlay renders. */
    private val state = OverlayState()

    private val pickFiles = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        uris.forEach { sendUri(it) }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        lastOrientation = resources.configuration.orientation
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        settings = AppSettings(this)
        files = FileStore(this)
        DiagLog.installCrashNet(this)

        root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        surfaceView = SurfaceView(this)
        root.addView(surfaceView, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT, Gravity.CENTER,
        ))
        cursorView = ImageView(this).apply {
            scaleType = ImageView.ScaleType.FIT_XY
            visibility = View.GONE
            // The host draws nothing and sends no image: the arrow is made
            // here. Handing the view its bitmap at creation time is the whole
            // of v0.3.30 - see showCursorBitmap().
            showCursorBitmap(this, arrowCursor.bitmap)
            // Let touches fall through to the video surface.
            isClickable = false
            isFocusable = false
            // The pointer must never be covered by the app's own UI (v0.3.28).
            // Since v0.3.37 that is guaranteed by cursorLayer, which holds
            // this view alone and sits above the overlay - an elevation on the
            // child itself would only add a shadow clip we do not want.
        }
        // Added last, on top of the Compose overlay (see the end of onCreate).
        // The pointer is the one thing that has to be above everything else:
        // stacking it under the overlay put it behind the translucent edge
        // handle, which sits exactly where the pointer enters this screen when
        // the monitor is to the left of the main one (v0.3.28).

        input = InputController(surfaceView) { client }
        input.mode = settings.inputMode
        input.onModifiersChanged = {
            state.modifiers.clear()
            state.modifiers.addAll(input.modifiers)
        }
        // 会话起步就同步一次「触控 → 隐藏主机烘焙指针」的状态，避免从上次
        // 的触控模式重连后，帧里先带一支箭头，等用户再切一次模式才消失。
        cursorHiddenByMode = input.mode == InputMode.SCROLL
        state.inputMode.value = input.mode
        state.showStats.value = settings.showStats
        state.hostName.value = intent.getStringExtra(EXTRA_NAME) ?: host()

        keyboardView = KeyboardInputView(this, input)
        root.addView(keyboardView, FrameLayout.LayoutParams(1, 1))

        val overlay = ComposeView(this).apply {
            setContent { ExtendoTheme(dark = true) { StreamOverlay(state, actions) } }
        }
        root.addView(overlay, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.MATCH_PARENT, FrameLayout.LayoutParams.MATCH_PARENT,
        ))
        // Above the overlay, so nothing the app draws can hide the pointer.
        // The layer is given the video's rectangle by fitSurface(), and clips
        // its child to it: since v0.3.37 the pointer is allowed to hang off
        // the picture at an edge (that is what Windows does), so the cut has
        // to happen at the picture's border rather than the screen's - with
        // letterboxing the two are not the same.
        cursorLayer = FrameLayout(this).apply {
            clipChildren = true
            isClickable = false
            isFocusable = false
            // Same guarantee the pointer had when it sat directly in root:
            // above the Compose overlay, whatever gets added later.
            elevation = 1_000f
        }
        root.addView(cursorLayer, FrameLayout.LayoutParams(1, 1, Gravity.CENTER))
        cursorLayer.addView(cursorView, FrameLayout.LayoutParams(1, 1, Gravity.TOP or Gravity.START))
        setContentView(root)
        hideSystemBars()

        surfaceView.holder.addCallback(this)
        setupTouch()
        root.addOnLayoutChangeListener { _, l, t, r, b, _, _, _, _ ->
            fitSurface()
            onScreenResized(r - l, b - t)
        }
        // Test hook: export the diagnostic log shortly after startup, so the
        // whole export path can be exercised without touching the UI.
        if (intent.getBooleanExtra(EXTRA_EXPORT_LOGS, false)) {
            Handler(Looper.getMainLooper()).postDelayed({ exportLogs() }, 4000)
        }
    }

    private fun host() = intent.getStringExtra(EXTRA_HOST) ?: "127.0.0.1"

    /**
     * The row the user tapped. Kept so a session that comes up can record its
     * result against the record it started from, and merge a provisional row
     * into the machine's own (v0.5.7).
     */
    private val planKey: String get() = intent.getStringExtra(EXTRA_PLAN_KEY).orEmpty()

    /**
     * Addresses to dial, in order: IPv4, IPv6, then the domain. Built by the
     * home screen from the saved record; a manual entry arrives as a single
     * address.
     */
    private fun plan(): List<HostAddress> {
        // 记录里那份地址表更新（主机刚报过新的 v4/v6），重连就按它来，
        // 而不是启动时快照的旧地址。
        settings.machines.firstOrNull { it.key == planKey && it.addresses.isNotEmpty() }
            ?.let { return it.order() }
        val raw = intent.getStringArrayListExtra(EXTRA_PLAN).orEmpty()
        val out = raw.mapNotNull { item ->
            val parts = item.split('|')
            if (parts.size < 3) return@mapNotNull null
            val value = parts[1].trim()
            if (value.isEmpty()) return@mapNotNull null
            HostAddress(parts[0], value, parts[2].toIntOrNull() ?: Protocol.DEFAULT_PORT)
        }
        if (out.isNotEmpty()) return out
        val h = host()
        return listOf(HostAddress(addressKind(h), h, intent.getIntExtra(EXTRA_PORT, Protocol.DEFAULT_PORT)))
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            hideSystemBars()
            // Android only lets the focused app read the clipboard.
            pushClipboard()
        }
    }

    @Suppress("DEPRECATION")
    private fun hideSystemBars() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            window.setDecorFitsSystemWindows(false)
            window.insetsController?.let {
                it.hide(WindowInsets.Type.systemBars())
                it.systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            }
        } else {
            window.decorView.systemUiVisibility = (View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
                or View.SYSTEM_UI_FLAG_FULLSCREEN
                or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
                or View.SYSTEM_UI_FLAG_LAYOUT_STABLE
                or View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
                or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN)
        }
    }

    /** Full physical screen size, in the orientation the tablet stands in. */
    @Suppress("DEPRECATION")
    private fun screenSize(): Triple<Int, Int, Int> {
        val metrics = DisplayMetrics()
        windowManager.defaultDisplay.getRealMetrics(metrics)
        // The root view fills the whole screen and is re-laid out on every
        // rotation, so its size is the screen as it currently stands. The
        // metrics are only a fallback: some tablets keep reporting the
        // build-time orientation there, which asked the PC for a portrait
        // desktop while the tablet lay flat.
        val rw = root.width
        val rh = root.height
        val (w, h) = if (rw > 0 && rh > 0) rw to rh else metrics.widthPixels to metrics.heightPixels
        // H.264 wants even numbers.
        return Triple(w and 1.inv(), h and 1.inv(), metrics.densityDpi)
    }

    private fun connect() {
        if (!surfaceReady || isFinishing || client != null) return
        val (w, h, dpi) = screenSize()
        connectedSize = w to h
        // The decoder's limit first (e.g. 2560x1600 fails on many MediaTek
        // decoders), then the user's resolution and scale choices.
        val decoder = DecoderLimits.choose(w, h, settings.fps.takeIf { it > 0 }?.toDouble() ?: 60.0)
        val (rw, rh) = settings.requestSize(decoder.width, decoder.height)
        Log.i(TAG, "screen ${w}x$h, decoder ${decoder.codecName} ${decoder.width}x${decoder.height}, request ${rw}x$rh")
        // Debug/testing override wins, otherwise always start from the
        // default hardware pick and the top of the variant ladder. Nothing is
        // persisted across sessions: a one-off downgrade used to get saved
        // and lock the device onto the software decoder forever.
        val overrideCodec = intent.getStringExtra(EXTRA_DECODER)
        val codecName = overrideCodec ?: decoder.codecName
        val request = StreamRequest(
            width = rw, height = rh, dpi = dpi,
            fps = settings.fps, bitrateKbps = settings.bitrateMbps * 1000,
            clipboard = settings.clipboardSync, decoderName = codecName,
            // Which monitor to show. Two devices can share one PC, one per
            // screen; the PC refuses a screen that already has a viewer.
            screen = settings.screen,
            // Always start at the top of the variant ladder; StreamClient
            // escalates down and reports back within the session if needed.
            decoderVariant = VideoDecoder.VARIANT_LOW_LATENCY,
        )
        if (state.phase.value != Phase.RECONNECTING) state.phase.value = Phase.CONNECTING
        client = StreamClient(
            host(), intent.getIntExtra(EXTRA_PORT, Protocol.DEFAULT_PORT),
            surfaceView.holder.surface, request, files, TrustStore(this), this,
            // v0.3.21: the address this name resolved to last time. The client
            // dials it first (3 s) and only asks DNS if that goes unanswered.
            hintAddress = intent.getStringExtra(EXTRA_HINT).orEmpty(),
            plan = plan(),
        ).also {
            Session.client = it
            it.start()
        }
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        if (newConfig.orientation == lastOrientation || lastOrientation == 0) return
        lastOrientation = newConfig.orientation
        Log.i(TAG, "orientation changed to $lastOrientation, reconnecting to match")
        if (client == null && !surfaceReady) return
        // The desktop layout on the PC must follow the tablet: drop the
        // session and start a new one with the size in the new orientation.
        // The root view's resize below does the same, whichever comes first.
        expectSurface = true
        disconnect()
        scheduleReconnect(900)
    }

    /**
     * Starts a session once the screen has settled, dropping any reconnect
     * that is still pending so a turn never leaves two sessions (and two
     * virtual displays) fighting over the same screen.
     */
    private fun scheduleReconnect(delayMs: Long) {
        val token = ++reconnectToken
        ui.postDelayed({
            if (token != reconnectToken || isFinishing) return@postDelayed
            disconnect()
            connect()
        }, delayMs)
    }

    /** A real turn: the root view now has another shape than the session. */
    private fun onScreenResized(w: Int, h: Int) {
        val (cw, ch) = connectedSize
        if (cw == 0 || ch == 0 || client == null) return
        if ((w > h) == (cw > ch)) return
        Log.i(TAG, "screen turned to ${w}x$h (was ${cw}x$ch), reconnecting")
        disconnect()
        scheduleReconnect(900)
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        surfaceReady = true
        val rotate = expectSurface
        expectSurface = false
        // A surface recreated for a rotation/resize: give the system a moment
        // to settle, then reconnect with the new size so the picture matches
        // without a manual reconnect.
        scheduleReconnect(if (rotate) 500 else 0)
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {}

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        surfaceReady = false
        // A new surface follows (rotation, resize): the close below is not an
        // error, so onClosed must not send the user back to the home screen.
        expectSurface = true
        reconnectToken++ // a pending connect would find no surface
        disconnect()
    }

    private fun disconnect() {
        client?.close()
        if (Session.client === client) Session.client = null
        client = null
    }

    override fun onStart() {
        super.onStart()
        if (settings.clipboardSync) clipboard.addPrimaryClipChangedListener(clipListener)
        holdWifi()
    }

    override fun onStop() {
        clipboard.removePrimaryClipChangedListener(clipListener)
        wifiLock?.takeIf { it.isHeld }?.release()
        wifiLock = null
        expectSurface = false
        super.onStop()
    }

    @Suppress("DEPRECATION")
    private fun holdWifi() {
        if (wifiLock?.isHeld == true) return
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            WifiManager.WIFI_MODE_FULL_LOW_LATENCY
        } else {
            WifiManager.WIFI_MODE_FULL_HIGH_PERF
        }
        wifiLock = runCatching {
            wifi.createWifiLock(mode, "extendo:stream").apply {
                setReferenceCounted(false)
                acquire()
            }
        }.onFailure { Log.w(TAG, "WiFi lock unavailable", it) }.getOrNull()
    }

    override fun onDestroy() {
        disconnect()
        super.onDestroy()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        // A hardware keyboard on the tablet types on the PC.
        val fromKeyboard = event.device?.isVirtual == false &&
            event.source and InputDevice.SOURCE_KEYBOARD == InputDevice.SOURCE_KEYBOARD &&
            event.keyCode !in listOf(KeyEvent.KEYCODE_VOLUME_UP, KeyEvent.KEYCODE_VOLUME_DOWN, KeyEvent.KEYCODE_BACK)
        if (fromKeyboard && !keyboardView.hasFocus() && input.onHardwareKey(event)) return true
        return super.dispatchKeyEvent(event)
    }

    // StreamClient.Listener (background threads)

    override fun onVerifyPc(code: String, answer: (Boolean) -> Unit) {
        // Automated test hook: accept the PC without showing the dialog.
        if (intent.getBooleanExtra(EXTRA_AUTO_TRUST, false)) {
            Log.i(TAG, "auto-trusting the PC (test mode), code=$code")
            answer(true)
            return
        }
        runOnUiThread {
            state.code.value = code
            state.phase.value = Phase.VERIFY
            state.verifyAnswer = { ok ->
                state.verifyAnswer = null
                state.phase.value = Phase.CONNECTING
                answer(ok)
            }
        }
    }

    override fun onHostAddrs(name: String, addresses: List<Pair<Int, String>>) {
        // The PC's own list wins over anything remembered: a changed IPv4 or a
        // new IPv6 replaces the stored one, so a dead address never comes back.
        runCatching {
            settings.applyHostReport(client?.peerFingerprint.orEmpty(), name, addresses)
        }
        if (name.isNotBlank()) {
            runOnUiThread { state.hostName.value = name }
        }
    }

    override fun onWaitingForApproval(code: String) {
        runOnUiThread {
            state.code.value = code
            state.phase.value = Phase.APPROVAL
        }
    }

    override fun onConnected() {
        // v0.5.7: one row per machine, keyed by the certificate fingerprint.
        // The row the user tapped is merged into it, so reaching the same PC
        // over IPv4 and later over IPv6 does not leave two entries behind.
        runCatching {
            val c = client ?: return@runCatching
            settings.recordSession(
                planKey = planKey,
                fingerprint = c.peerFingerprint,
                model = c.remoteName,
                plan = plan(),
                resolved = c.resolvedAddress,
                resolvedPort = c.resolvedPort.takeIf { it > 0 } ?: Protocol.DEFAULT_PORT,
            )
            if (c.remoteAddrs.isNotEmpty()) {
                settings.applyHostReport(c.peerFingerprint, c.remoteName, c.remoteAddrs)
            }
        }
        runOnUiThread {
            state.error.value = null
            if (state.phase.value == Phase.APPROVAL) state.phase.value = Phase.CONNECTING
        }
    }

    override fun onVideoSize(width: Int, height: Int) {
        runOnUiThread {
            videoWidth = width
            videoHeight = height
            input.videoWidth = width
            input.videoHeight = height
            state.resolution.value = "$width × $height"
            // Orientation follows the tablet itself (fullSensor in the
            // manifest): lay it flat sideways and the picture goes landscape,
            // stand it up and it goes portrait. The stream is re-fitted and
            // reconnected with the new screen size on rotation.
            fitSurface()
        }
    }

    override fun onFirstFrame() {
        runOnUiThread {
            state.phase.value = Phase.STREAMING
            pushClipboard()
            // 第一帧到手才真正把「触控 → 隐藏指针」状态推给主机：此前 client
            // 还在握手，send 会丢；晚一帧补发只可能多看到半秒箭头，无害。
            if (cursorHiddenByMode) client?.sendCursorHidden(true)
        }
    }

    override fun onCursor(
        visible: Boolean,
        dragging: Boolean,
        x: Float,
        y: Float,
        sourceWidth: Int,
        shape: Int,
        image: CursorImage?,
    ) {
        // v0.7.3：方向 A——主机把指针直接烘焙进视频帧（握手不再请求
        // FLAG_CURSOR_CHANNEL），本地这层箭头整段停用，否则会和帧里的
        // 指针叠成双箭头。MSG_CURSOR 仍照常读取丢弃（读循环靠它对齐流），
        // 这里直接收工。
        cursorView.visibility = View.GONE
        return
    }

    // 方向 A 之后这段本地绘制整体弃用，仅保留在此便于以后回退；
    // 不再被调用（onCursor 上面直接收工）。
    @Suppress("unused")
    private fun onCursorUnused(
        visible: Boolean,
        dragging: Boolean,
        x: Float,
        y: Float,
        sourceWidth: Int,
        shape: Int,
        image: CursorImage?,
    ) {
        runOnUiThread {
            val sw = surfaceView.width
            val sh = surfaceView.height
            // v0.6.10：「触控」模式按来源决定箭头显隐。触摸引起的指针更新（手指
            // 按着，或刚把指针跟到触点）把箭头藏起来——指针仍在主机侧落到触点，
            // 保证滚轮滚对手指那一块；窗口之外来的更新是电脑上的物理鼠标在动，
            // 照常把箭头画出来。切到「触控板」「鼠标」模式则始终显示。
            if (input.mode == InputMode.SCROLL && input.cursorHiddenByTouch()) {
                cursorView.visibility = View.GONE
                state.cursor.value = "触控（指针已隐藏）"
                logCursor(false, dragging, x, y, sw, sh, 0, 0, 0, 0)
                return@runOnUiThread
            }
            // A window drag makes the host's frame carry its own cursor, so
            // ours would be the second arrow. Yielding to the frame is now the
            // only behaviour: one pointer, at the cost of it advancing with
            // the video instead of the mouse (v0.3.35, was a setting since
            // v0.3.32).
            val yieldToFrame = dragging
            if (!visible || yieldToFrame || sw == 0 || sh == 0 || sourceWidth == 0) {
                cursorView.visibility = View.GONE
                state.cursor.value = when {
                    !visible -> "无"
                    yieldToFrame -> "拖动中（画面）"
                    else -> ""
                }
                logCursor(false, dragging, x, y, sw, sh, 0, 0, 0, 0)
                return@runOnUiThread
            }
            // 19 dp of box, of which the arrow uses 26/32, puts the visible
            // arrow at roughly 2.5 mm on a 450 dpi panel - smaller than the
            // 3.5 mm of v0.3.30..0.3.34, which covered too much of what it
            // pointed at. A standard shape is rasterised at exactly this size
            // from its path, so there is no bitmap to go soft (v0.3.35).
            val density = resources.displayMetrics.density
            val targetH = (19f * density).toInt().coerceAtLeast(16)

            var vec: CursorVectors.Rendered? = null
            if (shape > 0) {
                val key = (shape shl 20) or targetH
                if (key != vectorKey) {
                    vectorKey = key
                    vector = CursorVectors.render(shape, targetH)
                    cursorImage = null
                    vector?.let { showCursorBitmap(cursorView, it.bitmap, smooth = true) }
                }
                vec = vector
            } else {
                // A themed or animated cursor still arrives as pixels.
                vectorKey = -1
                vector = null
                if (image != null) {
                    cursorImage = image
                    showCursorBitmap(cursorView, image.bitmap, smooth = true)
                } else if (cursorView.drawable == null) {
                    // The host sends positions only (image is None). Setting
                    // the bitmap used to happen *inside* the image != null
                    // branch, so with the pointer channel the view stayed
                    // empty for the whole session: correctly sized, correctly
                    // positioned, and showing absolutely nothing. That was
                    // "it isn't small, it's simply not there" (v0.3.30).
                    showCursorBitmap(cursorView, (cursorImage ?: arrowCursor).bitmap)
                }
            }

            val w: Int
            val h: Int
            val hotX: Float
            val hotY: Float
            if (vec != null) {
                w = vec.bitmap.width
                h = vec.bitmap.height
                hotX = vec.hotX
                hotY = vec.hotY
            } else {
                val img = cursorImage ?: arrowCursor
                // Scale with the picture, but never below a size a pointer has
                // any business being. Working in density-independent units
                // instead of "12x16 pixels" is what makes it hold on a 450 dpi
                // panel, where the raw bitmap is 0.7 by 0.9 millimetres -
                // invisible, not small (v0.3.30).
                val byPicture = sw.toFloat() / sourceWidth
                val bySize = 22f * density / img.bitmap.height
                val scale = maxOf(byPicture, bySize)
                w = (img.bitmap.width * scale).toInt().coerceAtLeast(1)
                h = (img.bitmap.height * scale).toInt().coerceAtLeast(1)
                hotX = img.hotX * scale
                hotY = img.hotY * scale
            }
            val lp = cursorView.layoutParams
            if (lp.width != w || lp.height != h) {
                lp.width = w
                lp.height = h
                cursorView.layoutParams = lp
            }
            // Windows puts the *hot spot* on the pixel the mouse is on and
            // lets the rest of the glyph fall outside the screen. At the last
            // column you see the tip and nothing else; at the last row the
            // same (ASUS FAQ 1051465, and Microsoft's own answers forum). The
            // tip is the only thing that has to be where the mouse is.
            //
            // v0.3.28 did the opposite: it slid the whole pointer back inside
            // the picture so the arrow stayed fully visible. Visibility was
            // bought with position - at the last row the arrow was drawn
            // `height - hotY` pixels above the mouse, so the tip could never
            // reach the bottom of the screen, and the right edge had the same
            // offset. Reported as "the pointer cannot be pulled all the way
            // down" (v0.3.37). Three ends now behave the same: the PC viewer
            // has always mapped the hot spot and nothing else.
            val px = x * sw
            val py = y * sh
            // Only reachable if the picture is narrower than the pointer
            // itself (a window shrunk to a sliver): nothing to align to, so
            // keep what little is on screen.
            val tx = if (w > sw) 0f else px - hotX
            val ty = if (h > sh) 0f else py - hotY
            cursorView.translationX = tx
            cursorView.translationY = ty
            cursorView.visibility = View.VISIBLE
            // 调试读数每秒更新十次就够了。以前每条 MSG_CURSOR 都改一次（实测
            // 每秒三四百条），Compose 因此一直在重组，白白和画面抢主线程
            // （v0.3.39）。
            val nowMs = System.currentTimeMillis()
            if (nowMs - lastCursorStateAt >= 100) {
                lastCursorStateAt = nowMs
                state.cursor.value = "有 ${"%.2f".format(x)},${"%.2f".format(y)}" +
                    if (dragging) " 拖动" else ""
            }
            logCursor(true, dragging, x, y, sw, sh, w, h, tx.toInt(), ty.toInt())
        }
    }

    /**
     * Puts [bmp] in the pointer view.
     *
     * [smooth] off for the built-in arrow: it is 12x16 pixels of hard edges,
     * and nearest-neighbour keeps it crisp. On for a shape sent by the host,
     * which is a real Windows cursor with anti-aliased edges - enlarging that
     * without filtering turns it into a staircase (v0.3.33).
     */
    private fun showCursorBitmap(view: ImageView, bmp: Bitmap, smooth: Boolean = false) {
        view.setImageBitmap(bmp)
        (view.drawable as? BitmapDrawable)?.paint?.isFilterBitmap = smooth
    }

    /**
     * One line a second about the pointer, in the exported diagnostic file.
     *
     * "The arrow is missing" has two very different causes on this side - the
     * host never said it was visible, or it did and the arrow landed outside
     * the picture - and they are indistinguishable from the PC end (v0.3.28).
     */
    private fun logCursor(
        visible: Boolean, dragging: Boolean, x: Float, y: Float, sw: Int, sh: Int,
        w: Int, h: Int, tx: Int, ty: Int,
    ) {
        val now = System.currentTimeMillis()
        // 判据里不能再带坐标。v0.3.28 写的是 "$visible/$dragging/$tx,$ty"，
        // 而指针一直在动，于是每一条 MSG_CURSOR 都算"状态变了"、都写一行：
        // 实测每秒三四百行，6000 行的环形缓冲于是只剩二十秒历史，真正的错误
        // 全被指针日志挤掉了（v0.3.39）。现在只有可见性、拖动、尺寸变化才
        // 立刻写，位置变化最多每秒一行。
        val stamp = "$visible/$dragging/$w/$h"
        val changed = stamp != lastCursorLog
        if (!changed && now - lastCursorLogAt < 1000) return
        lastCursorLog = stamp
        lastCursorLogAt = now
        DiagLog.d(
            "Cursor",
            if (visible) {
                "visible=true drag=$dragging x=${"%.4f".format(x)} y=${"%.4f".format(y)} " +
                    "surface=${sw}x$sh at ${cursorLayer.left},${cursorLayer.top} -> " +
                    "${w}x$h at $tx,$ty " + viewState()
            } else {
                "visible=false drag=$dragging x=${"%.4f".format(x)} y=${"%.4f".format(y)} surface=${sw}x$sh"
            },
        )
    }

    /**
     * What the pointer view actually looks like to the renderer.
     *
     * If a future report is still "I cannot see the arrow" while this line says
     * `visible=true`, the answer is in here: never attached, not last in the
     * parent, or transparent (v0.3.29).
     */
    private fun viewState(): String {
        val parent = cursorView.parent as? ViewGroup
        val index = parent?.indexOfChild(cursorView) ?: -1
        val siblings = parent?.childCount ?: 0
        return "att=${cursorView.isAttachedToWindow} z=$index/$siblings " +
            "alpha=${cursorView.alpha} elev=${cursorView.elevation.toInt()} " +
            "drw=${cursorView.drawable != null} " +
            "density=${resources.displayMetrics.density}"
    }

    override fun onClipboard(text: String) {
        runOnUiThread {
            lastClip = text
            runCatching { clipboard.setPrimaryClip(ClipData.newPlainText("Extendo", text)) }
        }
    }

    override fun onTransfer(transfer: Transfer) {
        runOnUiThread {
            val i = state.transfers.indexOfFirst { it.id == transfer.id && it.incoming == transfer.incoming }
            if (i >= 0) state.transfers[i] = transfer else state.transfers.add(transfer)
            if (transfer.state != TransferState.RUNNING) {
                state.message.value = when {
                    transfer.state == TransferState.FAILED -> "无法传输 ${transfer.name}"
                    transfer.incoming -> "已保存 ${transfer.name} 到 Downloads/${FileStore.FOLDER}"
                    else -> "已发送 ${transfer.name} 到电脑"
                }
                ui.postDelayed({
                    state.transfers.removeAll { it.id == transfer.id && it.incoming == transfer.incoming }
                }, 2500)
            }
        }
    }

    override fun onDecoderConfig(codecName: String?, variant: Int) {
        // Session-local only — nothing is persisted, every connection starts
        // from the hardware pick and the top of the ladder again.
        Log.i(TAG, "decoder config (session only): codec $codecName variant $variant")
    }

    override fun onCodecNegotiated(codecMime: String, decoderName: String?) {
        runOnUiThread {
            state.codec.value = codecMime
            state.decoderName.value = decoderName ?: "默认解码器"
        }
    }

    override fun onStats(fps: Float, mbps: Float, queueMs: Int, hostSendMs: Int) {
        runOnUiThread {
            state.fps.floatValue = fps
            state.mbps.floatValue = mbps
            state.queueMs.intValue = queueMs
            state.hostSendMs.intValue = hostSendMs
        }
    }

    override fun onClosed(error: String?) {
        if (error != null) {
            runCatching {
                val failed = client?.attempts.orEmpty().filterNot { it.second }.map { it.first }
                settings.noteFailures(planKey, failed)
            }
        }
        runOnUiThread {
            if (isFinishing) return@runOnUiThread
            // 读并记住"是不是电脑主动断开"：下面会先把 client 置空（v0.3.37）。
            val saidBye = client?.hostSaidBye == true
            val takenOver = client?.hostTakenOver == true
            if (Session.client === client) Session.client = null
            client = null
            cursorView.visibility = View.GONE
            val surfaceComing = expectSurface || isChangingConfigurations
            if (!saidBye && settings.autoReconnect && (surfaceReady || surfaceComing)) {
                state.phase.value = Phase.RECONNECTING
                state.error.value = error ?: "连接已关闭"
                // connect() no-ops while the surface is away; the recreated
                // surface drives the actual reconnect.
                scheduleReconnect(2000)
            } else {
                expectSurface = false
                // 电脑点了「断开连接」：这已经不是故障，别再自动连回去。
                goHome(
                    if (saidBye) {
                        if (takenOver) "连接已切换到新设备" else "电脑已断开连接"
                    } else {
                        error ?: "电脑已关闭连接"
                    },
                )
            }
        }
    }

    private fun goHome(error: String?) {
        startActivity(Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP
            if (error != null) putExtra(MainActivity.EXTRA_ERROR, error)
        })
        finish()
    }

    private fun pushClipboard() {
        if (!settings.clipboardSync) return
        val c = client ?: return
        val text = runCatching { clipboard.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() }.getOrNull()
        if (text.isNullOrEmpty() || text == lastClip) return
        lastClip = text
        c.sendClipboard(text)
    }

    private fun sendUri(uri: Uri) {
        val c = client ?: return
        val (name, size) = FileStore.describe(this, uri)
        c.sendFile(name, size) { contentResolver.openInputStream(uri) ?: throw java.io.IOException("cannot open $name") }
    }

    /** Letterbox the surface to the video's aspect ratio. */
    private fun fitSurface() {
        val rw = root.width
        val rh = root.height
        if (videoWidth == 0 || videoHeight == 0 || rw == 0 || rh == 0) return
        val scale = minOf(rw.toFloat() / videoWidth, rh.toFloat() / videoHeight)
        val w = (videoWidth * scale).toInt()
        val h = (videoHeight * scale).toInt()
        val lp = surfaceView.layoutParams as FrameLayout.LayoutParams
        if (lp.width != w || lp.height != h) {
            lp.width = w
            lp.height = h
            lp.gravity = Gravity.CENTER
            surfaceView.layoutParams = lp
        }
        // The pointer layer follows the picture, not the screen: same size,
        // same gravity, so a flip at the edge is clipped by the video border.
        // Kept out of the branch above because the two can disagree on the
        // very first layout, when the surface already has its size.
        val clp = cursorLayer.layoutParams as FrameLayout.LayoutParams
        if (clp.width != w || clp.height != h) {
            clp.width = w
            clp.height = h
            clp.gravity = Gravity.CENTER
            cursorLayer.layoutParams = clp
        }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun setupTouch() {
        surfaceView.setOnTouchListener { _, e -> input.onTouch(e) }
        surfaceView.setOnGenericMotionListener { _, e -> input.onGenericMotion(e) }
    }

    private val actions = object : OverlayActions {
        override fun toggleKeyboard() {
            val show = !state.keyboard.value
            state.keyboard.value = show
            if (show) keyboardView.show() else keyboardView.hide()
        }

        override fun toggleInputMode() {
            // 三态循环：触控 → 触控板 → 鼠标（v0.6.6 起）。
            input.mode = input.mode.next
            settings.inputMode = input.mode
            state.inputMode.value = input.mode
            state.message.value = input.mode.label + "模式"
            // 方向 A：指针烤进视频帧。切进「触控」让主机停画指针（手指滚动
            // 时不再有 Windows 箭头追手）；切回其它模式让主机继续画。本地这
            // 层 cursorView 早已停用，但 GONE 一下能顺手清掉任何残留位图。
            val hidden = input.mode == InputMode.SCROLL
            if (hidden != cursorHiddenByMode) {
                cursorHiddenByMode = hidden
                client?.sendCursorHidden(hidden)
            }
            if (hidden) {
                cursorView.visibility = View.GONE
                state.cursor.value = "触控（指针已隐藏）"
            }
        }

        override fun toggleModifier(keysym: Int) = input.toggleModifier(keysym)

        override fun shortcut(keysym: Int, modifiers: List<Int>) {
            client?.tapKey(keysym, modifiers)
        }

        override fun key(keysym: Int) = input.type(keysym)

        override fun sendFiles() {
            pickFiles.launch(arrayOf("*/*"))
        }

        override fun toggleStats() {
            state.showStats.value = !state.showStats.value
            settings.showStats = state.showStats.value
        }

        override fun disconnect() {
            state.verifyAnswer?.invoke(false)
            this@StreamActivity.disconnect()
            goHome(null)
        }

        override fun exportLogs() {
            // NOTE: an unqualified call here resolves to this override and
            // would recurse forever (StackOverflowError, app crashed).
            this@StreamActivity.exportLogs()
        }
    }

    /** Dumps the app's diagnostic logcat lines and opens the share sheet. */
    private fun exportLogs() {
        val activity = this
        thread(name = "log-export") {
            val logText = try {
                val proc = ProcessBuilder(
                    "logcat", "-d", "-v", "time",
                    "StreamClient:V", "VideoDecoder:V", "StreamActivity:V",
                    "MainActivity:V", "AndroidRuntime:E", "*:S",
                ).redirectErrorStream(true).start()
                val bytes = proc.inputStream.readBytes()
                proc.waitFor()
                bytes.toString(Charsets.UTF_8)
            } catch (e: Exception) {
                "logcat dump failed: $e"
            }
            try {
                val stamp = SimpleDateFormat("MMdd-HHmmss", Locale.US).format(Date())
                val file = File(getExternalFilesDir(null), "extendo-diag-$stamp.log")
                val version = runCatching {
                    packageManager.getPackageInfo(packageName, 0).versionName
                }.getOrNull() ?: "?"
                file.writeText(
                    "Extendo $version / Android ${Build.VERSION.RELEASE} / ${Build.MODEL}\n" +
                        "===== 应用内日志（必定有内容）=====\n" +
                        DiagLog.dump() +
                        "\n\n===== logcat =====" +
                        "\n" + logText,
                )
                runOnUiThread {
                    val uri = FileProvider.getUriForFile(
                        activity, "${packageName}.fileprovider", file,
                    )
                    val send = Intent(Intent.ACTION_SEND).apply {
                        type = "text/plain"
                        putExtra(Intent.EXTRA_STREAM, uri)
                        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                    }
                    startActivity(Intent.createChooser(send, "分享诊断日志"))
                }
            } catch (e: Exception) {
                runOnUiThread { Toast.makeText(activity, "导出失败: $e", Toast.LENGTH_LONG).show() }
            }
        }
    }

    companion object {
        private const val TAG = "StreamActivity"
        const val EXTRA_HOST = "host"
        const val EXTRA_PORT = "port"
        const val EXTRA_NAME = "name"
        /** Saved addresses to dial in order, as "kind|value|port" (v0.5.7). */
        const val EXTRA_PLAN = "plan"
        /** The saved record this session started from (v0.5.7). */
        const val EXTRA_PLAN_KEY = "plan_key"
        /** Last resolved IP for [EXTRA_HOST]; dialled before any DNS lookup. */
        const val EXTRA_HINT = "hint_addr"
        /** Test hook: auto-accept the PC's pairing code without a dialog. */
        const val EXTRA_AUTO_TRUST = "auto_trust"
        /** Test hook: export the diagnostic log a few seconds after starting. */
        const val EXTRA_EXPORT_LOGS = "export_logs"
        /** Debug/testing: force a specific decoder name (--es decoder <name>). */
        const val EXTRA_DECODER = "decoder"
        // "_v2": the variant scale gained a rung (2 = low-latency + realtime,
        // 1 = low-latency only, 0 = plain), so old saved values must not be
        // reused under the new meaning.
        private const val PREF_STATS = "stats_enabled_v1"
    }
}

enum class Phase { CONNECTING, VERIFY, APPROVAL, STREAMING, RECONNECTING }

/** Observable state for the Compose overlay. */
class OverlayState {
    val phase = mutableStateOf(Phase.CONNECTING)
    val hostName = mutableStateOf("")
    val error = mutableStateOf<String?>(null)
    val resolution = mutableStateOf("")
    val fps = mutableFloatStateOf(0f)
    val mbps = mutableFloatStateOf(0f)
    /** 链路排队增量，毫秒；见 StreamClient.linkQueueMs。 */
    val queueMs = mutableIntStateOf(0)
    /** PC 报告的写 socket 平均耗时，毫秒。 */
    val hostSendMs = mutableIntStateOf(0)
    val showStats = mutableStateOf(false)
    /** Pointer as last reported ("有 x,y" / "无"), appended to the stats line. */
    val cursor = mutableStateOf("")
    /** Codec the host actually sends ("video/avc", "video/hevc", "video/av1"). */
    val codec = mutableStateOf("")
    /** Hardware decoder name we'll play it with (e.g. "c2.nv.hevc.decoder"). */
    val decoderName = mutableStateOf("")
    val inputMode = mutableStateOf(InputMode.DEFAULT)
    val keyboard = mutableStateOf(false)
    val modifiers = mutableStateListOf<Int>()
    val transfers = mutableStateListOf<Transfer>()
    val message = mutableStateOf<String?>(null)
    /** Pairing code shown while verifying a new PC. */
    val code = mutableStateOf("")
    var verifyAnswer: ((Boolean) -> Unit)? = null
}

interface OverlayActions {
    fun toggleKeyboard()
    fun toggleInputMode()
    fun toggleModifier(keysym: Int)
    fun shortcut(keysym: Int, modifiers: List<Int>)
    fun key(keysym: Int)
    fun sendFiles()
    fun toggleStats()
    fun disconnect()
    /** Dumps recent diagnostic logs and opens the share sheet. */
    fun exportLogs()
}
