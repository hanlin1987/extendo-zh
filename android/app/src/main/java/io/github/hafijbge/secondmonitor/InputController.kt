package io.github.hafijbge.secondmonitor

import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import kotlin.math.hypot

/**
 * Turns touches on the video into host input.
 *
 * Three modes (v0.6.10):
 * - **触控** ([InputMode.SCROLL]): tablet-style scrolling with a scroll wheel.
 *   Putting a finger down first moves the pointer to that spot, so the wheel
 *   scrolls exactly under the finger ("点哪滑哪"); touch-driven pointer updates
 *   hide the arrow, updates coming from the physical mouse show it again.
 *   One finger drag scrolls the page (content follows the finger, with a little
 *   inertia), tap = click, double tap = zoom (Ctrl + wheel), long press = right
 *   click. (v0.6.9: went back from native touch injection — some Windows
 *   sessions refuse touch injection and fell back to a left-button drag, which
 *   moved the pointer and could not scroll pages. The wheel works everywhere.)
 * - **触控板** ([InputMode.TOUCH]): fingers are real touches on the host screen.
 * - **鼠标** ([InputMode.TRACKPAD]): one finger moves the pointer, two fingers
 *   scroll, tap = click, long press then drag = drag.
 * A stylus or mouse always acts as an absolute pointer.
 */
class InputController(private val view: View, private val client: () -> StreamClient?) {
    var mode = InputMode.DEFAULT
    var videoWidth = 0
    var videoHeight = 0

    /** Modifiers latched from the sidebar; applied to the next key. */
    val modifiers = linkedSetOf<Int>()
    var onModifiersChanged: () -> Unit = {}

    private val slop = ViewConfiguration.get(view.context).scaledTouchSlop.toFloat()
    private val handler = Handler(Looper.getMainLooper())

    // Trackpad gesture state.
    private var downTime = 0L
    private var startX = 0f
    private var startY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var maxPointers = 0
    private var moved = false
    private var dragging = false
    private var scrolling = false
    private val longPress = Runnable {
        if (!moved && maxPointers == 1) {
            dragging = true
            client()?.sendMouseButton(Protocol.BUTTON_LEFT, true)
            view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        }
    }

    // Stylus/mouse button state.
    private var penDown = false

    // Scroll ("触控") gesture state.
    private var scrollStartX = 0f
    private var scrollStartY = 0f
    private var scrollLastX = 0f
    private var scrollLastY = 0f
    private var scrollMoved = false
    private var scrollScrolling = false
    private var scrollLongFired = false
    private var scrollVelX = 0f
    private var scrollVelY = 0f
    private var lastMoveAt = 0L
    private var lastTapAt = 0L
    private var lastTapX = 0f
    private var lastTapY = 0f
    private var pendingClick: Runnable? = null
    private var fling: Runnable? = null
    // v0.6.10：触控模式下画面箭头的显隐依据。手指按着、或刚由触摸把指针跟到
    // 触点（延迟单击补发也算）→ 隐藏；之外的 MSG_CURSOR 是物理鼠标在自己动 → 显示。
    private var scrollTouching = false
    private var lastTouchMoveAt = 0L
    private val scrollLongPress = Runnable {
        if (!scrollMoved && !scrollScrolling) {
            scrollLongFired = true
            client()?.let {
                it.sendMouseButton(Protocol.BUTTON_RIGHT, true)
                it.sendMouseButton(Protocol.BUTTON_RIGHT, false)
            }
            view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        }
    }

    fun onTouch(e: MotionEvent): Boolean {
        val c = client() ?: return true
        val tool = e.getToolType(e.actionIndex)
        if (tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_MOUSE ||
            tool == MotionEvent.TOOL_TYPE_ERASER
        ) {
            pointer(e, c)
            return true
        }
        when (mode) {
            // v0.6.9：「触控」回到滚轮模拟——原生触摸在部分 Windows 会话里会被
            // 拒绝并降级成左键拖拽（指针跟手、滚不动网页）。滚轮在所有环境都能用。
            // 指针虽落到触点，但画面上把这个箭头藏起来，看着就像没动。
            InputMode.SCROLL -> scrollTouch(e, c)
            InputMode.TOUCH -> touchscreen(e, c)
            InputMode.TRACKPAD -> trackpad(e, c)
        }
        return true
    }

    /** Stylus hover and mouse movement without buttons. */
    fun onGenericMotion(e: MotionEvent): Boolean {
        val c = client() ?: return false
        return when (e.actionMasked) {
            MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_HOVER_ENTER -> {
                c.sendMouseMoveTo(nx(e.x), ny(e.y))
                true
            }
            MotionEvent.ACTION_SCROLL -> {
                // Mouse wheel: about 3 lines (~50 px) per notch.
                c.sendScroll(-e.getAxisValue(MotionEvent.AXIS_HSCROLL) * 50f, -e.getAxisValue(MotionEvent.AXIS_VSCROLL) * 50f, true)
                true
            }
            else -> false
        }
    }

    private fun nx(x: Float) = (x / view.width.coerceAtLeast(1)).coerceIn(0f, 1f)
    private fun ny(y: Float) = (y / view.height.coerceAtLeast(1)).coerceIn(0f, 1f)

    /**
     * 「触控」模式下此刻是否应隐藏画面上的箭头（v0.6.10）。
     *
     * 手指按着，或最近 TOUCH_MOVE_HIDE_MS 内由触摸把指针跟到了触点（含延迟
     * 单击补发的那次移动）→ 隐藏；窗口之外来的指针更新——也就是电脑上的
     * 物理鼠标在自己动——照常显示。主机在指针静止时不发 MSG_CURSOR，所以
     * 鼠标停下后箭头停在原地，与「鼠标」模式行为一致。
     */
    fun cursorHiddenByTouch(): Boolean =
        scrollTouching || SystemClock.elapsedRealtime() - lastTouchMoveAt < TOUCH_MOVE_HIDE_MS

    /**
     * 「触控」模式：像在客户端上用，单指滑动翻页。
     *
     * 手指落下先把指针移到触点，滚轮就滚在手指这一块（"点哪滑哪"）；但画面上
     * 这个箭头在触控模式下是隐藏的（StreamActivity.onCursor），所以看着并不跳。
     * 单指滑动 = 滚动页面（内容跟手，松手带惯性）· 轻点 = 点击 · 双击 = 放大
     * （Ctrl+滚轮）· 长按 = 右键菜单。
     *
     * 双击判定要吃掉第一次点击：第一下先不立刻发，等一个 DOUBLE_TAP_MS 的窗口；
     * 窗口内来了第二下就当双击放大，否则补发单击。这样双击不会误触网页链接。
     */
    private fun scrollTouch(e: MotionEvent, c: StreamClient) {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                if (stopFling()) c.sendScroll(0f, 0f, true)
                // 手指落下把指针跟到触点：滚轮滚动、延迟单击、长按右键都落在手指处。
                // MOVE 阶段不再动指针，否则滚动落点会跟着手指漂。
                c.sendMouseMoveTo(nx(e.x), ny(e.y))
                scrollTouching = true
                lastTouchMoveAt = SystemClock.elapsedRealtime()
                scrollStartX = e.x
                scrollStartY = e.y
                scrollLastX = e.x
                scrollLastY = e.y
                scrollMoved = false
                scrollScrolling = false
                scrollLongFired = false
                scrollVelX = 0f
                scrollVelY = 0f
                lastMoveAt = e.eventTime
                handler.postDelayed(scrollLongPress, LONG_PRESS_MS)
            }
            MotionEvent.ACTION_MOVE -> {
                val dx = e.x - scrollLastX
                val dy = e.y - scrollLastY
                scrollLastX = e.x
                scrollLastY = e.y
                if (scrollLongFired) return // menu is open; this press is done
                if (!scrollMoved && hypot(e.x - scrollStartX, e.y - scrollStartY) > slop) {
                    scrollMoved = true
                    handler.removeCallbacks(scrollLongPress)
                }
                if (!scrollMoved) return
                // 第一下移动把待补发的单击取消掉：这是滑动，不是点击。
                pendingClick?.let { handler.removeCallbacks(it); pendingClick = null }
                scrollScrolling = true
                // Natural scrolling: content follows the finger.
                val k = gain(hypot(dx, dy))
                val sx = -dx * k
                val sy = -dy * k
                c.sendScroll(sx, sy, false)
                // Track velocity for the inertia after lift-off.
                val dt = (e.eventTime - lastMoveAt).coerceAtLeast(1L)
                scrollVelX = sx * 16f / dt
                scrollVelY = sy * 16f / dt
                lastMoveAt = e.eventTime
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                handler.removeCallbacks(scrollLongPress)
                scrollTouching = false
                when {
                    scrollLongFired -> {
                        // The long press already fired a right click; swallow the up.
                    }
                    scrollScrolling -> {
                        c.sendScroll(0f, 0f, true)
                        startFling()
                    }
                    e.actionMasked == MotionEvent.ACTION_UP -> onScrollTap(c, e.eventTime)
                }
                scrollLongFired = false
                scrollScrolling = false
            }
        }
    }

    /** 触控模式下的一次「点」：可能是单击，也可能是双击的第一下。 */
    private fun onScrollTap(c: StreamClient, now: Long) {
        val double = now - lastTapAt in 1..DOUBLE_TAP_MS &&
            hypot(lastTapX - scrollStartX, lastTapY - scrollStartY) < slop * 3
        if (double) {
            pendingClick?.let { handler.removeCallbacks(it) }
            pendingClick = null
            lastTapAt = 0L
            // Ctrl + wheel up = zoom in (browsers, most apps). One notch.
            c.sendKey(Keysyms.CTRL, true)
            c.sendScroll(0f, -40f, true)
            c.sendKey(Keysyms.CTRL, false)
            return
        }
        pendingClick?.let { handler.removeCallbacks(it); it.run() }
        pendingClick = null
        lastTapAt = now
        lastTapX = scrollStartX
        lastTapY = scrollStartY
        val x = scrollStartX
        val y = scrollStartY
        // Delay the single click by one double-tap window, so a second tap can
        // turn it into a zoom without also activating whatever was under it.
        val click = Runnable {
            client()?.let { c2 ->
                // 这次移动也是触摸引起的（补发单击），同样要压住箭头。
                lastTouchMoveAt = SystemClock.elapsedRealtime()
                c2.sendMouseMoveTo(nx(x), ny(y))
                c2.sendMouseButton(Protocol.BUTTON_LEFT, true)
                c2.sendMouseButton(Protocol.BUTTON_LEFT, false)
            }
            pendingClick = null
        }
        pendingClick = click
        handler.postDelayed(click, DOUBLE_TAP_MS)
    }

    /** After a scroll, keep moving with the last velocity, decaying, for a moment. */
    private fun startFling() {
        if (hypot(scrollVelX, scrollVelY) < 1.5f) return
        stopFling()
        val run = object : Runnable {
            var vx = scrollVelX
            var vy = scrollVelY
            override fun run() {
                val cc = client() ?: return
                if (hypot(vx, vy) < 1.2f) {
                    cc.sendScroll(0f, 0f, true)
                    fling = null
                    return
                }
                cc.sendScroll(vx, vy, false)
                vx *= 0.92f
                vy *= 0.92f
                handler.postDelayed(this, 16)
            }
        }
        fling = run
        handler.postDelayed(run, 16)
    }

    private fun stopFling(): Boolean {
        val running = fling != null
        fling?.let { handler.removeCallbacks(it) }
        fling = null
        return running
    }

    /**
     * 原生触摸注入：把每根手指作为真实 Windows 触摸点送出（主机端 InjectTouchInput）。
     * 供「触控板」模式使用；在部分 Windows 会话里会被拒绝并降级成左键拖拽。
     */
    private fun touchscreen(e: MotionEvent, c: StreamClient) {
        fun send(action: Int, i: Int) = c.sendTouch(action, e.getPointerId(i), nx(e.getX(i)), ny(e.getY(i)))
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> send(Protocol.TOUCH_DOWN, e.actionIndex)
            MotionEvent.ACTION_MOVE -> for (i in 0 until e.pointerCount) send(Protocol.TOUCH_MOVE, i)
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> send(Protocol.TOUCH_UP, e.actionIndex)
            MotionEvent.ACTION_CANCEL -> for (i in 0 until e.pointerCount) send(Protocol.TOUCH_CANCEL, i)
        }
    }

    private fun pointer(e: MotionEvent, c: StreamClient) {
        val i = e.actionIndex
        c.sendMouseMoveTo(nx(e.getX(i)), ny(e.getY(i)))
        val secondary = e.buttonState and (MotionEvent.BUTTON_STYLUS_PRIMARY or MotionEvent.BUTTON_SECONDARY) != 0
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                penDown = true
                c.sendMouseButton(if (secondary) Protocol.BUTTON_RIGHT else Protocol.BUTTON_LEFT, true)
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> if (penDown) {
                penDown = false
                c.sendMouseButton(Protocol.BUTTON_LEFT, false)
                c.sendMouseButton(Protocol.BUTTON_RIGHT, false)
            }
        }
    }

    /** Host pixels per view pixel, with a little acceleration for fast swipes. */
    private fun gain(distance: Float): Float {
        val base = if (view.width > 0 && videoWidth > 0) videoWidth.toFloat() / view.width else 1f
        return base * (1.2f + (distance / 40f).coerceAtMost(1.3f))
    }

    private fun centroid(e: MotionEvent): Pair<Float, Float> {
        var x = 0f
        var y = 0f
        for (i in 0 until e.pointerCount) {
            x += e.getX(i)
            y += e.getY(i)
        }
        return x / e.pointerCount to y / e.pointerCount
    }

    private fun trackpad(e: MotionEvent, c: StreamClient) {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                downTime = e.eventTime
                startX = e.x; startY = e.y
                lastX = e.x; lastY = e.y
                maxPointers = 1
                moved = false
                scrolling = false
                handler.postDelayed(longPress, LONG_PRESS_MS)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                maxPointers = maxOf(maxPointers, e.pointerCount)
                handler.removeCallbacks(longPress)
                val (x, y) = centroid(e)
                lastX = x; lastY = y
            }
            MotionEvent.ACTION_MOVE -> {
                val (x, y) = if (e.pointerCount > 1) centroid(e) else e.x to e.y
                val dx = x - lastX
                val dy = y - lastY
                lastX = x; lastY = y
                if (!moved && hypot(e.x - startX, e.y - startY) > slop) {
                    moved = true
                    handler.removeCallbacks(longPress)
                }
                if (!moved) return
                if (e.pointerCount >= 2) {
                    // Natural scrolling: content follows the fingers.
                    scrolling = true
                    val k = gain(0f)
                    c.sendScroll(-dx * k, -dy * k, false)
                } else if (maxPointers == 1) {
                    val k = gain(hypot(dx, dy))
                    c.sendMouseMoveBy(dx * k, dy * k)
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                // Keep moving smoothly with the remaining finger.
                val remaining = (0 until e.pointerCount).first { it != e.actionIndex }
                lastX = e.getX(remaining); lastY = e.getY(remaining)
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> {
                handler.removeCallbacks(longPress)
                val tap = !moved && e.eventTime - downTime < TAP_MS && e.actionMasked == MotionEvent.ACTION_UP
                when {
                    dragging -> {
                        dragging = false
                        c.sendMouseButton(Protocol.BUTTON_LEFT, false)
                    }
                    scrolling -> c.sendScroll(0f, 0f, true)
                    tap -> {
                        val button = when (maxPointers) {
                            1 -> Protocol.BUTTON_LEFT
                            2 -> Protocol.BUTTON_RIGHT
                            else -> Protocol.BUTTON_MIDDLE
                        }
                        c.sendMouseButton(button, true)
                        c.sendMouseButton(button, false)
                    }
                }
                scrolling = false
            }
        }
    }

    /** Types one keysym with any latched modifiers, then releases them. */
    fun type(keysym: Int) {
        val c = client() ?: return
        c.tapKey(keysym, modifiers.toList())
        if (modifiers.isNotEmpty()) {
            modifiers.clear()
            onModifiersChanged()
        }
    }

    fun toggleModifier(keysym: Int) {
        if (!modifiers.remove(keysym)) modifiers.add(keysym)
        onModifiersChanged()
    }

    /** Hardware keyboard on the tablet. Returns true if consumed. */
    fun onHardwareKey(e: KeyEvent): Boolean {
        val c = client() ?: return false
        if (e.keyCode == KeyEvent.KEYCODE_BACK || e.isSystem && e.keyCode != KeyEvent.KEYCODE_ESCAPE) return false
        val pressed = when (e.action) {
            KeyEvent.ACTION_DOWN -> true
            KeyEvent.ACTION_UP -> false
            else -> return false
        }
        val keysym = Keysyms.forKeyCode(e.keyCode)
            ?: e.unicodeChar.takeIf { it != 0 }?.let { Keysyms.forChar(it) }
            ?: return false
        c.sendKey(keysym, pressed)
        return true
    }

    companion object {
        private const val TAP_MS = 220L
        private const val LONG_PRESS_MS = 450L
        /** 双击窗口：第二下在这个时间内算双击（放大），否则补发单击。 */
        private const val DOUBLE_TAP_MS = 260L

        /**
         * 触摸把指针跟到触点后，压住画面箭头的时长（v0.6.10）。比 MSG_CURSOR
         * 的往返延迟宽裕；窗口外的指针更新即视为物理鼠标在动，照常显示箭头。
         */
        private const val TOUCH_MOVE_HIDE_MS = 1000L
    }
}

/** Keyboard bits shared by the soft keyboard view. */
internal fun Int.isPrintable() = this >= 0x20 && this != 0x7f
