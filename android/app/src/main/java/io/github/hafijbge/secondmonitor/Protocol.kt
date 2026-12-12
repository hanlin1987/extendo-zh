package io.github.hafijbge.secondmonitor

/** Wire protocol shared with the host. See docs/protocol.md. All integers big-endian. */
object Protocol {
    val MAGIC = byteArrayOf('S'.code.toByte(), 'M'.code.toByte(), 'O'.code.toByte(), 'N'.code.toByte())
    /** v7: the client says which monitor it wants (v6: UDP video option). */
    const val VERSION = 7
    /** [ClientHello] screen choice: the monitor with the desktop origin (0, 0). */
    const val SCREEN_PRIMARY = 0
    /** [ClientHello] screen choice: the first monitor that is not the primary one. */
    const val SCREEN_SECONDARY = 1
    /** [ClientHello] screen choice: let the PC hand out a free monitor. */
    const val SCREEN_AUTO = 0xFF
    /** Server hello deny reason: the session starts normally. */
    const val DENY_NONE = 0
    /** Server hello deny reason: that screen already has a viewer. */
    const val DENY_SCREEN_BUSY = 1
    /** Server hello deny reason: the PC has no such monitor. */
    const val DENY_NO_SUCH_SCREEN = 2
    /**
     * Server hello deny reason: the PC is already streaming to another device
     * (v0.5.7). One session at a time, so a second tablet is refused instead of
     * quietly taking over or splitting the machine.
     */
    const val DENY_HOST_BUSY = 3
    const val AUTH_OK = 0
    const val AUTH_PENDING = 1
    const val AUTH_DENIED = 2
    const val FLAG_CURSOR_OVERLAY = 1
    const val FLAG_CLIPBOARD = 2
    /** Mouse/touch input also goes over UDP (low latency), WiFi connections only. */
    const val FLAG_UDP_INPUT = 4
    /** Video also goes over UDP (fragmented + XOR parity, no retransmission). */
    const val FLAG_UDP_VIDEO = 8
    /**
     * The pointer comes as MSG_CURSOR updates and is drawn here, instead of
     * being baked into the frames (v0.4.4). The arrow then moves at the mouse's
     * rate rather than the stream's - at 25 fps a baked-in arrow only moves
     * every 40 ms, which is the "it jumps instead of following" feeling.
     */
    const val FLAG_CURSOR_CHANNEL = 16
    /**
     * Ask the PC to send MSG_HOST_ADDRS once the session is up (v0.5.6). The
     * flag is optional: an older host simply never answers.
     */
    const val FLAG_WANT_ADDRS = 32
    const val DEFAULT_PORT = 52020
    /** MSG_CURSOR flag: bit 0 visible, bit 1 image follows, bit 2 window drag. */
    const val CURSOR_FLAG_VISIBLE = 1
    const val CURSOR_FLAG_IMAGE = 2
    /**
     * The host is moving or resizing a window, so the duplicated frame already
     * carries a cursor of its own (v0.3.32). Drawing ours as well shows two
     * arrows as soon as the mouse outruns the video.
     */
    const val CURSOR_FLAG_DRAGGING = 4
    /**
     * A standard cursor shape id follows (v0.3.34). Drawing it as vectors keeps
     * the pointer sharp at any size; older viewers skip the extra byte.
     */
    const val CURSOR_FLAG_SHAPE = 8
    /**
     * The pointer is on a neighbouring screen, so one byte follows saying which
     * side (v0.8.0). One pointer for the whole desktop and one screen per
     * stream: without this the arrow of the screen it left simply vanished, and
     * "it went next door" looked exactly like "there is no pointer".
     */
    const val CURSOR_FLAG_AWAY = 16

    /** Standard Windows cursor shapes, the host's table in the same order. */
    const val SHAPE_ARROW = 1
    const val SHAPE_IBEAM = 2
    const val SHAPE_WAIT = 3
    const val SHAPE_CROSS = 4
    const val SHAPE_UPARROW = 5
    const val SHAPE_SIZENWSE = 6
    const val SHAPE_SIZENESW = 7
    const val SHAPE_SIZEWE = 8
    const val SHAPE_SIZENS = 9
    const val SHAPE_SIZEALL = 10
    const val SHAPE_NO = 11
    const val SHAPE_HAND = 12
    const val SHAPE_APPSTARTING = 13
    const val SHAPE_HELP = 14
    const val SHAPE_PIN = 15
    const val SHAPE_PERSON = 16
    const val DISCOVERY_PORT = 52021
    const val DISCOVERY_QUERY = "SMON_DISCOVER"
    const val DISCOVERY_REPLY = "SMON_HOST"
    /** Video codec carried in the stream (server hello codec byte). */
    const val CODEC_H264 = 1
    const val CODEC_H265 = 2
    const val CODEC_AV1 = 3

    /** Client hello flag: this device can decode HEVC. Older hosts ignore it. */
    const val FLAG_HEVC = 64
    /** Client hello flag: this device can decode AV1. Older hosts ignore it. */
    const val FLAG_AV1 = 128

    // Host -> client
    const val MSG_VIDEO = 1
    const val MSG_RESIZE = 2
    const val MSG_CURSOR = 3
    /**
     * The PC's user pressed "断开连接" and this is the last message (v0.3.37).
     * Payload: u8 reason. Arriving before the socket closes is what tells a
     * deliberate disconnect apart from a dropped link — without it the
     * auto-reconnect below pulled the tablet straight back into a session the
     * user had just ended on purpose.
     */
    const val MSG_BYE = 4
    /** MSG_BYE reason: the user ended the session from the PC. */
    const val BYE_USER = 1
    /** MSG_BYE reason: another device took over the session (v0.6.5). */
    const val BYE_TAKEN_OVER = 2
    /**
     * The PC's own name plus every address it can be reached at (v0.5.6).
     * Payload: u8 name length, name, u8 count, then count x (u8 family,
     * u8 length, address text). Sent only to a client that set
     * [FLAG_WANT_ADDRS], so the protocol version does not move.
     */
    const val MSG_HOST_ADDRS = 40
    /** [MSG_HOST_ADDRS] family byte: dotted-quad IPv4. */
    const val ADDR_V4 = 4
    /** [MSG_HOST_ADDRS] family byte: IPv6, without brackets or scope id. */
    const val ADDR_V6 = 6

    // Client -> host
    const val MSG_TOUCH = 10
    const val MSG_KEYFRAME = 11
    const val MSG_MOUSE = 12
    const val MSG_KEY = 13
    /** Payload: u16 local UDP port that will receive video. */
    const val MSG_UDP_VIDEO = 14
    /** UDP video isn't reaching us; the PC falls back to TCP video. */
    const val MSG_UDP_VIDEO_OFF = 15
    /** Payload: u16 fps + u32 kbit/s; the PC re-paces the stream live. */
    const val MSG_TUNE = 16
    /** Host -> viewer: live encoder rate (fps, kbit/s). */
    const val MSG_RATE = 17

    // Both directions
    const val MSG_CLIPBOARD = 20
    /**
     * Client -> host: whether to keep baking the pointer into the frames.
     * Payload: one byte, 0 = show, 1 = hide. The phone's touch mode asks the
     * host to hide the arrow so a single-finger scroll doesn't show the real
     * Windows cursor chasing the finger around the picture.
     */
    const val MSG_CURSOR_HIDDEN = 21
    const val MSG_FILE_BEGIN = 30
    const val MSG_FILE_DATA = 31
    const val MSG_FILE_END = 32

    const val TOUCH_DOWN = 0
    const val TOUCH_MOVE = 1
    const val TOUCH_UP = 2
    const val TOUCH_CANCEL = 3

    const val MOUSE_MOVE_TO = 0
    const val MOUSE_MOVE_BY = 1
    const val MOUSE_BUTTON = 2
    const val MOUSE_SCROLL = 3

    const val BUTTON_LEFT = 0
    const val BUTTON_RIGHT = 1
    const val BUTTON_MIDDLE = 2

    const val FILE_CHUNK = 128 * 1024
}
