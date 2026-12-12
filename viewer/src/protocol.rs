//! Wire protocol, mirrored from the host's `host/src/protocol.rs` (v7).
//!
//! All integers are big-endian. After the handshake every message is
//! `u8 type | u32 payload_len | payload`.

use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 4] = b"SMON";
pub const VERSION: u8 = 7;

/// [`ClientHello::screen`]: the monitor with the desktop origin (0, 0).
pub const SCREEN_PRIMARY: u8 = 0;
/// [`ClientHello::screen`]: the first monitor that is not the primary one.
pub const SCREEN_SECONDARY: u8 = 1;
/// [`ClientHello::screen`]: let the host hand out a free monitor.
pub const SCREEN_AUTO: u8 = 0xFF;

/// [`ServerHello::deny`]: the session starts normally.
pub const DENY_NONE: u8 = 0;
/// The screen this viewer asked for already has a viewer.
pub const DENY_SCREEN_BUSY: u8 = 1;
/// The host has no such monitor.
pub const DENY_NO_SUCH_SCREEN: u8 = 2;
/// The host already has a viewer streaming and only serves one at a time.
pub const DENY_HOST_BUSY: u8 = 3;

pub const AUTH_OK: u8 = 0;
/// The PC is asking the user; another auth byte follows.
pub const AUTH_PENDING: u8 = 1;
pub const AUTH_DENIED: u8 = 2;

pub const DEFAULT_PORT: u16 = 52020;
pub const DISCOVERY_PORT: u16 = 52021;
pub const DISCOVERY_QUERY: &[u8] = b"SMON_DISCOVER";
pub const DISCOVERY_REPLY: &[u8] = b"SMON_HOST";
pub const CODEC_H264: u8 = 1;

/// Client hello flag: draw the host's pointer into the frames.
///
/// The host has one real pointer for the whole desktop; a viewer that cannot
/// follow it (a phone, or a PC window that hides its own cursor) has to ask
/// for it to be part of the picture.
pub const FLAG_CURSOR_OVERLAY: u8 = 1;
/// Client hello flag: mouse input also goes over UDP (low latency).
pub const FLAG_UDP_INPUT: u8 = 4;
/// Client hello flag: video also goes over UDP with per-frame FEC.
pub const FLAG_UDP_VIDEO: u8 = 8;
/// Client hello flag: the host sends the pointer as its own message stream
/// (`MSG_CURSOR`) instead of drawing it into the video frames (v0.4.5).
///
/// The arrow then moves at the rate the host samples the pointer instead of
/// the frame rate, and costs no capture, no encode and no bandwidth.
pub const FLAG_CURSOR_CHANNEL: u8 = 16;

/// v0.3.11: video is served over TCP only.
///
/// One switch for every place that cares - the hello flags and whether a
/// datagram receive socket is opened at all. Flip it to `true` to bring the
/// old UDP path back on both sides.
pub const VIDEO_OVER_UDP: bool = false;

// Host -> viewer
pub const MSG_VIDEO: u8 = 1;
pub const MSG_RESIZE: u8 = 2;
pub const MSG_CURSOR: u8 = 3;
/// Host -> viewer: the PC's user ended the session on purpose (v0.3.37).
///
/// Arrives as the last message before the socket closes. Without it every
/// disconnect looked like a dropped link and the auto-reconnect below pulled
/// the user straight back into a session they had just ended.
pub const MSG_BYE: u8 = 4;
/// Host -> viewer: another device took over the session (v0.6.5).
pub const BYE_TAKEN_OVER: u8 = 2;

/// Host -> viewer: the rate the encoder is actually running at (v0.7.5).
///
/// Payload: `u16` fps, `u32` kbit/s, `u16` average socket write cost in ms.
/// The last field is the host's own congestion signal; the first two are what
/// this viewer needs in order to answer with a sensible [`MSG_TUNE`] — echoing
/// a bitrate it never learned would otherwise override the host's ceiling.
pub const MSG_RATE: u8 = 17;

/// Host -> viewer: the PC's own addresses, plus its computer name (v0.6.2，
/// 主机端 v0.5.4 起提供）。
///
/// IPv4 的包里装不下 IPv6 字面量，字面量里也装不下域名，所以「从没用过的那
/// 一族」只能由主机自己说。只在客户端 hello 里带了 [`FLAG_WANT_ADDRS`] 时才
/// 会发，而且紧跟 server hello —— 没带这个 flag 的旧客户端永远收不到，
/// 所以协议版本号不用动。
///
/// Payload: `u8` name length, UTF-8 name, `u8` count, then per entry
/// `u8` family ([`ADDR_V4`] / [`ADDR_V6`]), `u8` byte length, UTF-8 address.
pub const MSG_HOST_ADDRS: u8 = 40;
/// [`MSG_HOST_ADDRS`] 的 family 字节：点分十进制的 IPv4。
pub const ADDR_V4: u8 = 4;
/// [`MSG_HOST_ADDRS`] 的 family 字节：IPv6，不带方括号和 scope id。
pub const ADDR_V6: u8 = 6;

/// Client hello flag: 请主机在 server hello 之后发一条 [`MSG_HOST_ADDRS`]。
pub const FLAG_WANT_ADDRS: u8 = 32;

// Viewer -> host
#[allow(dead_code)]
pub const MSG_KEYFRAME: u8 = 11;
pub const MSG_MOUSE: u8 = 12;
pub const MSG_KEY: u8 = 13;
/// Viewer -> host over TCP: the port of its UDP video socket.
pub const MSG_UDP_VIDEO: u8 = 14;
/// Client -> host: UDP video isn't arriving; the host falls back to TCP.
pub const MSG_UDP_VIDEO_OFF: u8 = 15;
/// Viewer -> host: live fps / bitrate (v0.7.5), applied to the running encoder.
pub const MSG_TUNE: u8 = 16;

/// Largest host message we accept (a video access unit).
const MAX_HOST_PAYLOAD: u32 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ClientHello {
    pub width: u16,
    pub height: u16,
    pub dpi: u16,
    pub flags: u8,
    /// 0 = host default.
    pub fps: u8,
    /// 0 = host default.
    pub bitrate_kbps: u32,
    pub name: String,
    /// Stable random id, hex encoded.
    pub device_id: String,
    /// Which monitor to show (v7): primary, secondary, or auto.
    pub screen: u8,
}

/// Exactly the byte layout `read_client_hello` on the host expects.
pub fn write_client_hello(w: &mut impl Write, h: &ClientHello) -> io::Result<()> {
    let name = h.name.as_bytes();
    let name = &name[..name.len().min(255)];
    let id = decode_hex16(&h.device_id).unwrap_or([0u8; 16]);
    let mut buf = Vec::with_capacity(11 + 8 + name.len());
    buf.extend_from_slice(MAGIC);
    buf.push(VERSION);
    buf.extend_from_slice(&h.width.to_be_bytes());
    buf.extend_from_slice(&h.height.to_be_bytes());
    buf.extend_from_slice(&h.dpi.to_be_bytes());
    buf.push(h.flags);
    buf.push(h.fps);
    buf.extend_from_slice(&h.bitrate_kbps.to_be_bytes());
    buf.push(name.len() as u8);
    buf.extend_from_slice(name);
    buf.extend_from_slice(&id);
    buf.push(h.screen);
    w.write_all(&buf)
}

/// One monitor the host offers, from the v7 server hello.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScreenInfo {
    pub width: u16,
    pub height: u16,
    pub primary: bool,
    pub busy: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ServerHello {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    pub codec: u8,
    /// UDP port for mouse input; 0 = input stays on the TCP stream.
    pub udp_port: u16,
    /// v7: why the session was refused, [`DENY_NONE`] when it starts.
    pub deny: u8,
    /// v7: the monitor this session got; 0xFF for a virtual one.
    pub assigned: u8,
}

pub fn read_server_hello(
    r: &mut impl Read,
    screens: &mut Vec<ScreenInfo>,
) -> io::Result<ServerHello> {
    let mut buf = [0u8; 12];
    r.read_exact(&mut buf)?;
    if &buf[0..4] != MAGIC {
        return Err(invalid("bad magic"));
    }
    let mut hello = ServerHello {
        version: buf[4],
        width: u16::from_be_bytes([buf[5], buf[6]]),
        height: u16::from_be_bytes([buf[7], buf[8]]),
        codec: buf[9],
        udp_port: u16::from_be_bytes([buf[10], buf[11]]),
        deny: DENY_NONE,
        assigned: 0xFF,
    };
    // v7 appends the monitor hand-out. A v6 host echoes 6 and stops, so this
    // block must stay behind the version check or it would block forever.
    if hello.version >= 7 {
        let mut head = [0u8; 3];
        r.read_exact(&mut head)?;
        hello.deny = head[0];
        hello.assigned = head[1];
        let count = head[2] as usize;
        screens.clear();
        for _ in 0..count {
            let mut s = [0u8; 5];
            r.read_exact(&mut s)?;
            screens.push(ScreenInfo {
                width: u16::from_be_bytes([s[0], s[1]]),
                height: u16::from_be_bytes([s[2], s[3]]),
                primary: s[4] & 1 != 0,
                busy: s[4] & 2 != 0,
            });
        }
    }
    Ok(hello)
}

pub struct Message {
    pub kind: u8,
    pub payload: Vec<u8>,
}

pub fn read_message(r: &mut impl Read) -> io::Result<Message> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    if len > MAX_HOST_PAYLOAD {
        return Err(invalid("message too large"));
    }
    let mut payload = vec![0u8; len as usize];
    r.read_exact(&mut payload)?;
    Ok(Message {
        kind: header[0],
        payload,
    })
}

/// 解析 [`MSG_HOST_ADDRS`]：`u8` 名字长度 + 名字 + `u8` 条数 + 逐条
/// （`u8` family、`u8` 长度、UTF-8 地址）。
///
/// 报文截断时返回已经解析出来的部分，主机多发一条不会让整条消息作废。
pub fn read_host_addrs(payload: &[u8]) -> Option<(String, Vec<(u8, String)>)> {
    let name_len = *payload.first()? as usize;
    if payload.len() < 1 + name_len {
        return None;
    }
    let name = String::from_utf8_lossy(&payload[1..1 + name_len]).trim().to_string();
    let mut i = 1 + name_len;
    let mut out: Vec<(u8, String)> = Vec::new();
    if payload.len() <= i {
        return Some((name, out));
    }
    let count = payload[i] as usize;
    i += 1;
    for _ in 0..count {
        if i + 1 >= payload.len() {
            break;
        }
        let family = payload[i];
        let len = payload[i + 1] as usize;
        i += 2;
        if i + len > payload.len() {
            break;
        }
        let text = String::from_utf8_lossy(&payload[i..i + len]).trim().to_string();
        i += len;
        if !text.is_empty() {
            out.push((family, text));
        }
    }
    Some((name, out))
}

/// Mouse input, matching the host's trackpad message set.
///
/// v0.4.0：客户端只做观看，不再构造这些事件；定义保留，供主机协议与
/// 压测工具共用，所以这里显式允许未使用。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum MouseEvent {
    /// Absolute position, 0.0..=1.0 of the video.
    /// 0..1 是本屏；按住拖出画面时允许越界，主机换算到相邻屏。
    MoveTo { x: f32, y: f32 },
    Button { button: MouseButton, pressed: bool },
    /// Scroll in host pixels.
    Scroll { dx: f32, dy: f32 },
}

pub fn write_mouse(w: &mut impl Write, m: MouseEvent) -> io::Result<()> {
    let (kind, mut p): (u8, Vec<u8>) = match m {
        MouseEvent::MoveTo { x, y } => (0, float_pair(x, y)),
        MouseEvent::Button { button, pressed } => (
            2,
            vec![
                match button {
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Left => 0,
                },
                pressed as u8,
            ],
        ),
        MouseEvent::Scroll { dx, dy } => {
            let mut p = float_pair(dx, dy);
            p.push(0); // finish flag; we send one message per gesture tick
            (3, p)
        }
    };
    // The length field covers the kind byte plus the payload, exactly what
    // the host's read_client_message expects as the message payload.
    let mut buf = Vec::with_capacity(5 + 1 + p.len());
    buf.push(MSG_MOUSE);
    buf.extend_from_slice(&((p.len() + 1) as u32).to_be_bytes());
    buf.push(kind);
    buf.append(&mut p);
    w.write_all(&buf)
}

/// Keyboard event as an X11 keysym, matching the host's `MSG_KEY` layout
/// (keysym u32 big-endian, then a pressed byte). Text uses Unicode keysyms
/// (0x0100_0000 + code point), special keys use classic X11 values.
#[allow(dead_code)]
pub fn write_key(w: &mut impl Write, keysym: u32, pressed: bool) -> io::Result<()> {
    let mut buf = Vec::with_capacity(5 + 5);
    buf.push(MSG_KEY);
    buf.extend_from_slice(&5u32.to_be_bytes());
    buf.extend_from_slice(&keysym.to_be_bytes());
    buf.push(pressed as u8);
    w.write_all(&buf)
}

#[allow(dead_code)]
pub fn write_keyframe_request(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&[MSG_KEYFRAME, 0, 0, 0, 0])
}

/// Tells the host which local UDP port receives the video stream.
pub fn write_udp_video(w: &mut impl Write, port: u16) -> io::Result<()> {
    let mut buf = Vec::with_capacity(7);
    buf.push(MSG_UDP_VIDEO);
    buf.extend_from_slice(&2u32.to_be_bytes());
    buf.extend_from_slice(&port.to_be_bytes());
    w.write_all(&buf)
}

/// Tells the host to stop sending UDP video (it isn't getting through) and
/// carry frames over TCP again.
pub fn write_udp_video_off(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&[MSG_UDP_VIDEO_OFF, 0, 0, 0, 0])
}

/// Viewer -> host: live frame rate and bitrate (v0.7.5).
///
/// The host applies this to the running encoder without reconnecting. The
/// viewer sends it when its decoder cannot keep up with the rate the host
/// chose — a software H.264 decoder on a 2560×1600 stream is the common case —
/// so the alternative is not "keep the quality", it is a TCP queue that grows
/// without bound and a picture that runs seconds behind the mouse.
pub fn write_tune(w: &mut impl Write, fps: u16, bitrate_kbps: u32) -> io::Result<()> {
    let mut buf = Vec::with_capacity(11);
    buf.push(MSG_TUNE);
    buf.extend_from_slice(&6u32.to_be_bytes());
    buf.extend_from_slice(&fps.to_be_bytes());
    buf.extend_from_slice(&bitrate_kbps.to_be_bytes());
    w.write_all(&buf)
}

/// Parses [`MSG_RATE`] into `(fps, kbit/s)`. The write-cost field is dropped:
/// it is the host's congestion signal, not something this side can act on.
pub fn read_rate(payload: &[u8]) -> Option<(u16, u32)> {
    if payload.len() < 6 {
        return None;
    }
    Some((
        u16::from_be_bytes([payload[0], payload[1]]),
        u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]),
    ))
}

fn float_pair(x: f32, y: f32) -> Vec<u8> {
    let mut v = Vec::with_capacity(8);
    v.extend_from_slice(&x.to_be_bytes());
    v.extend_from_slice(&y.to_be_bytes());
    v
}

fn decode_hex16(s: &str) -> Option<[u8; 16]> {
    let bytes = s.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

// —— MSG_CURSOR：指针独立通道（v0.4.5） ——
//
// 和主机 `protocol::write_cursor` 一一对应。字段顺序不能动：
//
//   u8   flags        bit0 visible / bit1 image / bit2 dragging / bit3 shape
//   f32  x            **归一化**，0..1 相对这台显示器
//   f32  y
//   u16  source_width 显示器像素宽，只用来让客户端按物理大小选取尺寸
//   [u16 w][u16 h][u16 hot_x][u16 hot_y][RGBA 预乘]   ← bit1
//   [u8  shape]                                        ← bit3
//   [u8  away]                                         ← bit4，永远最后
//
// shape 放在最末尾是为了让不认这一位的旧客户端「读完自己认识的字节、
// 剩下的跳过」，所以老版本不会因为一个新增字节而错位。
//
// v0.8.6: 跨屏指针取消（Extendo 是 Sunshine 的专用副屏）。`away` 尾字节和
// bit4 保留只为读老报文兼容——当前主机恒发 0，不再追加这个字节，也不会有
// 越界坐标。解析照旧支持，是从旧版本平滑过渡，不是还在用这个功能。
pub const CURSOR_FLAG_VISIBLE: u8 = 1;
pub const CURSOR_FLAG_IMAGE: u8 = 2;
pub const CURSOR_FLAG_DRAGGING: u8 = 4;
pub const CURSOR_FLAG_SHAPE: u8 = 8;
/// 历史字段：指针在相邻屏上。当前不再产生，仅为兼容旧报文保留。
pub const CURSOR_FLAG_AWAY: u8 = 16;

/// 主机发来的一张指针位图（自定义主题光标）。
#[derive(Debug, Clone)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    /// 预乘 RGBA，长度 = width * height * 4。
    pub rgba: Vec<u8>,
}

/// 一次指针更新。`x`/`y` 是归一化坐标，乘上画面矩形就是窗口里的位置。
#[derive(Debug, Clone)]
pub struct CursorUpdate {
    /// 归一化坐标，恒定在 0..1（v0.8.6 起跨屏取消，不再有越界值）。
    pub x: f32,
    pub y: f32,
    /// Windows 桌面在本屏有没有指针。
    pub visible: bool,
    /// 历史字段：指针在隔壁屏的方向。当前主机恒发 0，保留仅为兼容旧报文。
    pub away: u8,
    pub dragging: bool,
    /// 0 = 没有形状编号，用 `image` 或回退成箭头。
    pub shape: u8,
    pub image: Option<CursorImage>,
}

/// 解析 MSG_CURSOR 的 payload。返回 None 说明报文不完整。
pub fn read_cursor(p: &[u8]) -> Option<CursorUpdate> {
    if p.len() < 11 {
        return None;
    }
    let flags = p[0];
    let x = f32::from_be_bytes([p[1], p[2], p[3], p[4]]);
    let y = f32::from_be_bytes([p[5], p[6], p[7], p[8]]);
    let mut at = 11usize;
    let mut image = None;
    if flags & CURSOR_FLAG_IMAGE != 0 {
        if p.len() < at + 8 {
            return None;
        }
        let rd = |i: usize| u16::from_be_bytes([p[i], p[i + 1]]) as usize;
        let (w, h) = (rd(at), rd(at + 2));
        let (hot_x, hot_y) = (rd(at + 4), rd(at + 6));
        at += 8;
        let need = w * h * 4;
        if p.len() < at + need {
            return None;
        }
        if w > 0 && h > 0 {
            image = Some(CursorImage {
                width: w as u16,
                height: h as u16,
                hot_x: hot_x as u16,
                hot_y: hot_y as u16,
                rgba: p[at..at + need].to_vec(),
            });
        }
        at += need;
    }
    // 形状编号在最后一位。旧式主机没有这一位，`at` 停在末尾，shape 保持 0。
    let shape = if flags & CURSOR_FLAG_SHAPE != 0 && at < p.len() {
        at += 1;
        p[at - 1]
    } else {
        0
    };
    // `away` 跟在形状之后，只在指针离开本屏时出现。
    let away = if flags & CURSOR_FLAG_AWAY != 0 && at < p.len() {
        p[at]
    } else {
        0
    };
    Some(CursorUpdate {
        x,
        y,
        visible: flags & CURSOR_FLAG_VISIBLE != 0,
        away,
        dragging: flags & CURSOR_FLAG_DRAGGING != 0,
        shape,
        image,
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    /// 主机在指针离开本屏时，把 `away` 字节跟在形状编号后面。
    ///
    /// 两个性质一起验：坐标可以越过 1.0（否则"往右走多远"没法表达），
    /// 以及多出来的那一位被读成方向而不是被当成坏报文丢掉。
    #[test]
    fn cursor_reads_the_side_the_pointer_left_through() {
        let mut p = Vec::new();
        p.push(CURSOR_FLAG_VISIBLE | CURSOR_FLAG_SHAPE | CURSOR_FLAG_AWAY);
        p.extend_from_slice(&1.25f32.to_be_bytes());
        p.extend_from_slice(&0.5f32.to_be_bytes());
        p.extend_from_slice(&2560u16.to_be_bytes());
        p.push(1); // shape: arrow
        p.push(2); // away: right
        let c = read_cursor(&p).expect("parse");
        assert!((c.x - 1.25).abs() < 1e-6);
        assert!(c.visible);
        assert_eq!(c.away, 2);
        assert_eq!(c.shape, 1);

        // 老报文（没有 bit4）读出来 away 是 0，和以前完全一样。
        let mut old = p.clone();
        old[0] &= !CURSOR_FLAG_AWAY;
        old.pop();
        let c = read_cursor(&old).expect("parse");
        assert_eq!(c.away, 0);
        assert_eq!(c.shape, 1);
    }

    /// `MSG_TUNE` 必须逐字节对上主机 `read_client_message` 的读法：
    /// kind + 4 字节大端长度 + u16 fps + u32 kbit/s。
    #[test]
    fn tune_message_matches_the_host_layout() {
        let mut buf = Vec::new();
        write_tune(&mut buf, 25, 12_000).expect("write_tune");
        assert_eq!(buf.len(), 11);
        assert_eq!(buf[0], MSG_TUNE);
        assert_eq!(u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]), 6);
        assert_eq!(u16::from_be_bytes([buf[5], buf[6]]), 25);
        assert_eq!(
            u32::from_be_bytes([buf[7], buf[8], buf[9], buf[10]]),
            12_000
        );
    }

    /// `MSG_RATE` 的三个字段里只用前两个；截断的报文不能当 0 帧率用。
    #[test]
    fn rate_payload_is_read_or_rejected() {
        let full = [0u8, 30, 0, 0, 0x27, 0x10, 0, 5];
        assert_eq!(read_rate(&full), Some((30, 10_000)));
        assert_eq!(read_rate(&full[..5]), None);
        assert_eq!(read_rate(&[]), None);
    }

    /// 拖出画面时发出去的越界坐标要原样上线，不能在写报文这一层被夹掉。
    #[test]
    fn mouse_move_does_not_clamp_overshoot() {
        let mut buf = Vec::new();
        write_mouse(&mut buf, MouseEvent::MoveTo { x: 1.25, y: -0.25 }).unwrap();
        assert_eq!(buf[1..5], [0, 0, 0, 9]);
        assert_eq!(buf[5], 0); // MoveTo kind
        assert_eq!(f32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]), 1.25);
        assert_eq!(f32::from_be_bytes([buf[10], buf[11], buf[12], buf[13]]), -0.25);
    }
}
