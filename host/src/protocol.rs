//! Wire protocol shared with the Android viewer. See `docs/protocol.md`.
//!
//! All integers are big-endian. After the handshake every message is
//! `u8 type | u32 payload_len | payload`.

use std::io::{self, Read, Write};

pub const MAGIC: &[u8; 4] = b"SMON";
/// v7: the client says which monitor it wants (one host, up to two viewers).
///
/// The host still accepts v6 and treats it as "pick a screen for me", so an
/// older viewer keeps working; what it cannot do is choose.
pub const VERSION: u8 = 7;
/// Oldest client hello still accepted. Anything older is refused.
pub const MIN_VERSION: u8 = 6;

/// [`ClientHello::screen`]: the monitor with the desktop origin (0, 0).
pub const SCREEN_PRIMARY: u8 = 0;
/// [`ClientHello::screen`]: the first monitor that is not the primary one.
pub const SCREEN_SECONDARY: u8 = 1;
/// [`ClientHello::screen`]: let the host hand out a free monitor.
pub const SCREEN_AUTO: u8 = 0xFF;

/// [`ServerHello`] deny reason: the session starts normally.
pub const DENY_NONE: u8 = 0;
/// The screen the client asked for already has a viewer.
pub const DENY_SCREEN_BUSY: u8 = 1;
/// The host has no such monitor (asked for the secondary on a single-screen
/// machine, say).
pub const DENY_NO_SUCH_SCREEN: u8 = 2;
/// The host already has a viewer streaming (v0.5.7: one client at a time).
pub const DENY_HOST_BUSY: u8 = 3;

/// Sent by the host after the client hello (v4).
pub const AUTH_OK: u8 = 0;
/// The PC is asking the user; another auth byte follows.
pub const AUTH_PENDING: u8 = 1;
pub const AUTH_DENIED: u8 = 2;
pub const DEFAULT_PORT: u16 = 52020;
pub const DISCOVERY_PORT: u16 = 52021;
pub const DISCOVERY_QUERY: &[u8] = b"SMON_DISCOVER";
/// Video codec actually carried in the stream (server hello codec byte).
/// H.264 is the only codec every viewer understands; HEVC and AV1 are
/// negotiated: a viewer that did not ask for them never receives them, so an
/// old viewer's "unsupported codec" check stays satisfied.
pub const CODEC_H264: u8 = 1;
pub const CODEC_H265: u8 = 2;
pub const CODEC_AV1: u8 = 3;

// Host -> client
pub const MSG_VIDEO: u8 = 1;
pub const MSG_RESIZE: u8 = 2;
pub const MSG_CURSOR: u8 = 3;
/// Host -> client: the user pressed「断开连接」in the Extendo window.
///
/// Sent as the last thing on the stream, right before the socket closes, so
/// the viewer can tell a deliberate disconnect from a link failure. A viewer
/// that never sees one must keep its auto-reconnect; one that does must stop
/// (v0.3.37). Payload: `u8` reason, see [`BYE_USER`].
pub const MSG_BYE: u8 = 4;

/// [`MSG_BYE`] reason: the user ended the session from the PC.
pub const BYE_USER: u8 = 1;
/// [`MSG_BYE`] reason: a newly connected viewer took over the session.
pub const BYE_TAKEN_OVER: u8 = 2;

// Client -> host
pub const MSG_TOUCH: u8 = 10;
pub const MSG_KEYFRAME: u8 = 11;
pub const MSG_MOUSE: u8 = 12;
pub const MSG_KEY: u8 = 13;
/// Client -> host over TCP: the port of the viewer's UDP video socket.
pub const MSG_UDP_VIDEO: u8 = 14;
/// Client -> host over TCP: UDP video isn't reaching the client (no
/// heartbeat); the host should stop sending it and fall back to TCP.
pub const MSG_UDP_VIDEO_OFF: u8 = 15;
/// Client -> host over TCP: change the stream rate on the fly (fps u16,
/// bitrate kbps u32). Sent when the viewer's decoder can't keep up or the
/// link drops too many packets.
pub const MSG_TUNE: u8 = 16;
/// Host -> viewer: the rate the encoder is actually running at (v0.3.9).
/// Without it a viewer that asked for "auto" has no idea what the host chose,
/// so its rate controller starts from a guess - and in v0.3.8 that guess was
/// 12 Mbit/s on a link the host had opened at 3, which turned every first
/// window into real congestion loss (mosaic until the ladder bottomed out).
pub const MSG_RATE: u8 = 17;

// Both directions
pub const MSG_CLIPBOARD: u8 = 20;
/// Client -> host: whether to keep baking the pointer into the frames.
///
/// Direction A draws the pointer on the host (baked into the frames), so a
/// phone that switches to "touch" mode - single-finger scroll - used to see
/// the real Windows arrow chase the finger around the picture. That mode
/// used to hide a locally-drawn arrow; now the client tells the host to stop
/// baking it instead. Payload: one byte, 0 = show, 1 = hide.
pub const MSG_CURSOR_HIDDEN: u8 = 21;
pub const MSG_FILE_BEGIN: u8 = 30;
pub const MSG_FILE_DATA: u8 = 31;
pub const MSG_FILE_END: u8 = 32;
/// Host -> viewer: the addresses this PC answers on, sent once right after the
/// server hello when the viewer asked for them (v0.5.4).
///
/// Without this a viewer can only ever remember the address it just used: an
/// IPv4 session says nothing about the IPv6 literal, and a literal says
/// nothing about the name. The tablet then has one way in and no fallback for
/// the next network - the exact case that used to leave "the same PC" as two
/// separate rows.
///
/// Payload: `u8` name length, the host name in UTF-8, `u8` count, then per
/// entry `u8` family ([`ADDR_V4`] / [`ADDR_V6`]), `u8` byte length, UTF-8
/// address. Skipped entirely by hosts that predate it, and by viewers that do
/// not set [`FLAG_WANT_ADDRS`] - so the protocol version does not move.
pub const MSG_HOST_ADDRS: u8 = 40;
/// [`MSG_HOST_ADDRS`] family byte: dotted-quad IPv4.
pub const ADDR_V4: u8 = 4;
/// [`MSG_HOST_ADDRS`] family byte: IPv6, written without brackets or scope id.
pub const ADDR_V6: u8 = 6;

/// Client hello flag: the viewer draws the pointer itself (MSG_CURSOR).
pub const FLAG_CURSOR_OVERLAY: u8 = 1;
/// Client hello flag: sync clipboard text both ways.
pub const FLAG_CLIPBOARD: u8 = 2;
/// Client hello flag: mouse/touch input also goes over UDP (low latency).
pub const FLAG_UDP_INPUT: u8 = 4;
/// Client hello flag: video also goes over UDP with per-frame FEC.
pub const FLAG_UDP_VIDEO: u8 = 8;
/// Client hello flag: the viewer draws the pointer itself and wants it as
/// [`MSG_CURSOR`] updates instead of baked into the frames (v0.4.4).
///
/// `FLAG_CURSOR_OVERLAY` asked for the arrow to be *drawn into* the picture,
/// which ties the pointer to the frame rate: at 25 fps the arrow only moves
/// every 40 ms, and every twitch of the mouse costs a full-screen copy plus an
/// encode. A viewer that can draw the arrow itself asks for this instead.
pub const FLAG_CURSOR_CHANNEL: u8 = 16;
/// Client hello flag: send [`MSG_HOST_ADDRS`] once the session is up (v0.5.4).
///
/// Opt-in rather than automatic because the message follows the server hello,
/// which older viewers read to a fixed length. A host that sent it unasked
/// would hand a v6 viewer bytes it would try to parse as the next message
/// header; a viewer that sets this flag is guaranteed to know about it.
pub const FLAG_WANT_ADDRS: u8 = 32;
/// Client hello flag: this viewer can decode HEVC (H.265). Honoured only
/// when the host's hardware can encode it; otherwise the stream stays H.264.
pub const FLAG_HEVC: u8 = 64;
/// Client hello flag: this viewer can decode AV1. Same rules as [`FLAG_HEVC`].
pub const FLAG_AV1: u8 = 128;

/// Largest client message we accept; file chunks are the biggest.
const MAX_CLIENT_PAYLOAD: u32 = 1024 * 1024;
/// File data is sent in chunks this big so video keeps flowing.
pub const FILE_CHUNK: usize = 128 * 1024;

#[derive(Debug, Clone)]
pub struct ClientHello {
    pub version: u8,
    pub width: u16,
    pub height: u16,
    pub dpi: u16,
    pub flags: u8,
    /// 0 = host default.
    pub fps: u8,
    /// 0 = host default.
    pub bitrate_kbps: u32,
    pub name: String,
    /// Random id the app generated once, hex encoded (v4).
    pub device_id: String,
    /// Which monitor to show: [`SCREEN_PRIMARY`], [`SCREEN_SECONDARY`] or
    /// [`SCREEN_AUTO`] (v7; a v6 viewer always reads as auto).
    pub screen: u8,
}

pub fn read_client_hello(r: &mut impl Read) -> io::Result<ClientHello> {
    let mut buf = [0u8; 11];
    r.read_exact(&mut buf)?;
    if &buf[0..4] != MAGIC {
        return Err(invalid("bad magic"));
    }
    let version = buf[4];
    if version < MIN_VERSION || version > VERSION {
        return Err(invalid(format!("unsupported protocol version {version}")));
    }
    let flags = read_u8(r)?;
    let fps = read_u8(r)?;
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    let bitrate_kbps = u32::from_be_bytes(b);
    let len = read_u8(r)? as usize;
    let mut name = vec![0u8; len];
    r.read_exact(&mut name)?;
    let mut id = [0u8; 16];
    r.read_exact(&mut id)?;
    // v7 appends the monitor choice after everything else, so a v6 hello is
    // exactly the bytes above and there is nothing to read.
    let screen = if version >= 7 { read_u8(r)? } else { SCREEN_AUTO };
    Ok(ClientHello {
        version,
        width: u16::from_be_bytes([buf[5], buf[6]]),
        height: u16::from_be_bytes([buf[7], buf[8]]),
        dpi: u16::from_be_bytes([buf[9], buf[10]]),
        flags,
        fps,
        bitrate_kbps,
        name: String::from_utf8_lossy(&name).into_owned(),
        device_id: id.iter().map(|b| format!("{b:02x}")).collect(),
        screen,
    })
}

/// One monitor the host can show, advertised in the server hello (v7) so the
/// viewer can list them by size and say which are taken.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScreenInfo {
    pub width: u16,
    pub height: u16,
    pub primary: bool,
    pub busy: bool,
}

impl ScreenInfo {
    fn flags(&self) -> u8 {
        u8::from(self.primary) | (u8::from(self.busy) << 1)
    }
}

/// `version` echoes the client's, so older viewers still accept the reply.
/// v5 appends the UDP input port (0 = input stays on the TCP stream).
///
/// v7 appends the monitor hand-out: the deny reason, the monitor this session
/// got, how many the host has, and one `w u16 | h u16 | flags u8` record each.
/// Everything is written for v7 only - a v6 viewer reads this struct to a
/// fixed length, and an extra byte would shift everything after it.
#[allow(clippy::too_many_arguments)]
pub fn write_server_hello(
    w: &mut impl Write,
    version: u8,
    width: u16,
    height: u16,
    udp_port: u16,
    screens: &[ScreenInfo],
    assigned: u8,
    deny: u8,
    codec: u8,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(16);
    buf.extend_from_slice(MAGIC);
    buf.push(version);
    buf.extend_from_slice(&width.to_be_bytes());
    buf.extend_from_slice(&height.to_be_bytes());
    buf.push(codec);
    buf.extend_from_slice(&udp_port.to_be_bytes());
    if version >= 7 {
        buf.push(deny);
        buf.push(assigned);
        buf.push(screens.len().min(255) as u8);
        for s in screens.iter().take(255) {
            buf.extend_from_slice(&s.width.to_be_bytes());
            buf.extend_from_slice(&s.height.to_be_bytes());
            buf.push(s.flags());
        }
    }
    w.write_all(&buf)
}

pub fn write_auth(w: &mut impl Write, result: u8) -> io::Result<()> {
    w.write_all(&[result])?;
    w.flush()
}

fn write_message(w: &mut impl Write, kind: u8, payload: &[&[u8]]) -> io::Result<()> {
    let len: usize = payload.iter().map(|p| p.len()).sum();
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..5].copy_from_slice(&(len as u32).to_be_bytes());
    w.write_all(&header)?;
    for p in payload {
        w.write_all(p)?;
    }
    Ok(())
}

pub fn write_video(w: &mut impl Write, pts_us: u64, data: &[u8]) -> io::Result<()> {
    write_message(w, MSG_VIDEO, &[&pts_us.to_be_bytes(), data])
}

pub fn write_resize(w: &mut impl Write, width: u16, height: u16) -> io::Result<()> {
    write_message(
        w,
        MSG_RESIZE,
        &[&width.to_be_bytes(), &height.to_be_bytes()],
    )
}

/// Says goodbye *before* the socket goes away (v0.3.37). Without it the viewer
/// only sees EOF — indistinguishable from a dropped link, so it reconnects and
/// the PC's「断开连接」button appears to do nothing.
pub fn write_bye(w: &mut impl Write, reason: u8) -> io::Result<()> {
    write_message(w, MSG_BYE, &[&[reason]])?;
    w.flush()
}

/// The addresses this PC answers on (v0.5.4). Sent once, after the server
/// hello, only to a viewer that set [`FLAG_WANT_ADDRS`].
///
/// The host enumerates its own interfaces instead of trusting anything the
/// viewer could infer. IPv4 cannot carry an IPv6 literal and a literal cannot
/// carry a name, so this is the only way one session can teach the tablet
/// every route to the same machine.
pub fn write_host_addrs(
    w: &mut impl Write,
    name: &str,
    addrs: &[(u8, String)],
) -> io::Result<()> {
    let mut payload = Vec::with_capacity(64 + addrs.len() * 48);
    let name_bytes = name.as_bytes();
    let name_len = name_bytes.len().min(60);
    payload.push(name_len as u8);
    payload.extend_from_slice(&name_bytes[..name_len]);
    payload.push(addrs.len().min(255) as u8);
    for (family, value) in addrs.iter().take(255) {
        let bytes = value.as_bytes();
        let len = bytes.len().min(255);
        payload.push(*family);
        payload.push(len as u8);
        payload.extend_from_slice(&bytes[..len]);
    }
    write_message(w, MSG_HOST_ADDRS, &[&payload])
}

/// The live stream rate. Old viewers skip unknown message types by length,
/// so this needs no protocol bump.
///
/// v0.3.13: the report now carries the observed cost of writing a frame to
/// the socket. Over TCP that is the only honest congestion signal there is -
/// the viewer sees no loss at all, so it cannot tell a healthy link from one
/// whose send buffer is permanently full. The host can, because it is the one
/// blocking in write().
///
/// The field is appended, so a viewer built before this still reads the first
/// six bytes and skips the rest: protocol version stays 6.
pub fn write_rate(
    w: &mut impl Write,
    fps: u16,
    kbps: u32,
    send_ms: u16,
) -> io::Result<()> {
    write_message(
        w,
        MSG_RATE,
        &[&fps.to_be_bytes(), &kbps.to_be_bytes(), &send_ms.to_be_bytes()],
    )
}

pub fn write_cursor(w: &mut impl Write, c: &crate::backend::CursorUpdate) -> io::Result<()> {
    let mut payload = Vec::with_capacity(24);
    // bit 0: visible, bit 1: image follows, bit 2: a window drag is in
    // progress, so the frame carries a cursor too, bit 3: a shape id follows,
    // bit 4: one byte says which side of this screen the pointer is on.
    // Viewers that predate a bit simply ignore it - and they already skip
    // whatever they did not read, so trailing bytes stay compatible
    // (v0.3.32, v0.3.34, v0.8.0).
    //
    // The `away` byte travels last for the same reason the shape id does: the
    // image block has to stay where older readers look for it. An old viewer
    // gets a position outside 0..1 for a pointer that left this screen, which
    // it clamps to the edge - near enough to "the pointer is over there" that
    // the picture still makes sense.
    let flags = (c.visible as u8)
        | ((c.image.is_some() as u8) << 1)
        | ((c.dragging as u8) << 2)
        | ((c.shape.is_some() as u8) << 3)
        | (((c.away != 0) as u8) << 4);
    payload.push(flags);
    payload.extend_from_slice(&c.x.to_be_bytes());
    payload.extend_from_slice(&c.y.to_be_bytes());
    payload.extend_from_slice(&(c.source_width.min(u16::MAX as u32) as u16).to_be_bytes());
    if let Some(img) = &c.image {
        for v in [img.width, img.height, img.hot_x, img.hot_y] {
            payload.extend_from_slice(&(v.min(u16::MAX as u32) as u16).to_be_bytes());
        }
        payload.extend_from_slice(&img.rgba);
    }
    // The shape id goes last so the image block stays where older readers
    // expect it.
    if let Some(shape) = c.shape {
        payload.push(shape.id());
    }
    if c.away != 0 {
        payload.push(c.away);
    }
    write_message(w, MSG_CURSOR, &[&payload])
}

pub fn write_clipboard(w: &mut impl Write, text: &str) -> io::Result<()> {
    write_message(w, MSG_CLIPBOARD, &[text.as_bytes()])
}

pub fn write_file_begin(w: &mut impl Write, id: u32, size: u64, name: &str) -> io::Result<()> {
    let name = name.as_bytes();
    let name = &name[..name.len().min(u16::MAX as usize)];
    write_message(
        w,
        MSG_FILE_BEGIN,
        &[
            &id.to_be_bytes(),
            &size.to_be_bytes(),
            &(name.len() as u16).to_be_bytes(),
            name,
        ],
    )
}

pub fn write_file_data(w: &mut impl Write, id: u32, data: &[u8]) -> io::Result<()> {
    write_message(w, MSG_FILE_DATA, &[&id.to_be_bytes(), data])
}

pub fn write_file_end(w: &mut impl Write, id: u32, ok: bool) -> io::Result<()> {
    write_message(w, MSG_FILE_END, &[&id.to_be_bytes(), &[(!ok) as u8]])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchAction {
    Down,
    Move,
    Up,
    Cancel,
}

/// A touch point in normalized video coordinates (0.0..=1.0).
#[derive(Debug, Clone, Copy)]
pub struct Touch {
    pub action: TouchAction,
    pub id: u8,
    pub x: f32,
    pub y: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Trackpad-mode input from the device.
#[derive(Debug, Clone, Copy)]
pub enum MouseEvent {
    /// Absolute position in the source frame. 0..1 is on the frame; values
    /// outside that range mean the pointer was dragged past an edge and are
    /// mapped to the neighbouring screen by the host's virtual-desktop input.
    MoveTo {
        x: f32,
        y: f32,
    },
    /// Relative motion in host pixels.
    MoveBy {
        dx: f32,
        dy: f32,
    },
    Button {
        button: MouseButton,
        pressed: bool,
    },
    /// Smooth scroll in host pixels. `finish` ends a scroll gesture.
    Scroll {
        dx: f32,
        dy: f32,
        #[cfg_attr(windows, allow(dead_code))]
        finish: bool,
    },
}

pub enum ClientMessage {
    Touch(Touch),
    KeyframeRequest,
    Mouse(MouseEvent),
    /// X11 keysym; text uses Unicode keysyms (0x0100_0000 + code point).
    Key {
        keysym: u32,
        pressed: bool,
    },
    /// The viewer's UDP video-receive port (video then streams over UDP).
    UdpVideo(u16),
    /// The viewer gave up on UDP video; carry frames over TCP again.
    UdpVideoOff,
    /// Viewer-requested stream rate: fps and bitrate in kbps.
    Tune { fps: u16, bitrate_kbps: u32 },
    Clipboard(String),
    /// Viewer asked the host to stop (true) or resume (false) baking the
    /// pointer into the frames (touch mode vs. the others).
    CursorHidden(bool),
    FileBegin {
        id: u32,
        size: u64,
        name: String,
    },
    FileData {
        id: u32,
        data: Vec<u8>,
    },
    FileEnd {
        id: u32,
        ok: bool,
    },
    Unknown(u8),
}

pub fn read_client_message(r: &mut impl Read) -> io::Result<ClientMessage> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
    if len > MAX_CLIENT_PAYLOAD {
        return Err(invalid(format!(
            "message too large: type={} len={} (header {:02x?})",
            header[0], len, header
        )));
    }
    let mut p = vec![0u8; len as usize];
    r.read_exact(&mut p)?;
    parse_client_payload(header[0], &p)
}

/// One client message arrives as a single UDP datagram with the same
/// `type | len | payload` framing as over TCP.
pub fn parse_datagram(buf: &[u8]) -> io::Result<ClientMessage> {
    if buf.len() < 5 {
        return Err(invalid("datagram too short"));
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > MAX_CLIENT_PAYLOAD as usize || buf.len() != 5 + len {
        return Err(invalid("bad datagram length"));
    }
    parse_client_payload(buf[0], &buf[5..])
}

fn parse_client_payload(kind: u8, p: &[u8]) -> io::Result<ClientMessage> {
    let f32_at = |i: usize| f32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    let u32_at = |i: usize| u32::from_be_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    Ok(match kind {
        MSG_TOUCH if p.len() >= 10 => ClientMessage::Touch(Touch {
            action: match p[0] {
                0 => TouchAction::Down,
                1 => TouchAction::Move,
                2 => TouchAction::Up,
                _ => TouchAction::Cancel,
            },
            id: p[1],
            x: f32_at(2).clamp(0.0, 1.0),
            y: f32_at(6).clamp(0.0, 1.0),
        }),
        MSG_KEYFRAME => ClientMessage::KeyframeRequest,
        MSG_MOUSE if !p.is_empty() => match (p[0], p.len()) {
            // 0..1 是本屏，越界是"指针从这条边走到隔壁屏"：PC 客户端按住
            // 拖出画面时会发 1.0x，主机 move_to() 用 VIRTUALDESK 把它换算到
            // 相邻屏。只把明显离谱的值挡在 -1..2（一块屏的范围）。
            (0, 9..) => ClientMessage::Mouse(MouseEvent::MoveTo {
                x: f32_at(1).clamp(-1.0, 2.0),
                y: f32_at(5).clamp(-1.0, 2.0),
            }),
            (1, 9..) => ClientMessage::Mouse(MouseEvent::MoveBy {
                dx: f32_at(1),
                dy: f32_at(5),
            }),
            (2, 3..) => ClientMessage::Mouse(MouseEvent::Button {
                button: match p[1] {
                    1 => MouseButton::Right,
                    2 => MouseButton::Middle,
                    _ => MouseButton::Left,
                },
                pressed: p[2] != 0,
            }),
            (3, 10..) => ClientMessage::Mouse(MouseEvent::Scroll {
                dx: f32_at(1),
                dy: f32_at(5),
                finish: p[9] != 0,
            }),
            _ => ClientMessage::Unknown(MSG_MOUSE),
        },
        MSG_KEY if p.len() >= 5 => ClientMessage::Key {
            keysym: u32_at(0),
            pressed: p[4] != 0,
        },
        MSG_UDP_VIDEO if p.len() >= 2 => {
            ClientMessage::UdpVideo(u16::from_be_bytes([p[0], p[1]]))
        }
        MSG_UDP_VIDEO_OFF => ClientMessage::UdpVideoOff,
        MSG_TUNE if p.len() >= 6 => ClientMessage::Tune {
            fps: u16::from_be_bytes([p[0], p[1]]),
            bitrate_kbps: u32_at(2),
        },
        MSG_CLIPBOARD => ClientMessage::Clipboard(String::from_utf8_lossy(&p).into_owned()),
        MSG_CURSOR_HIDDEN => ClientMessage::CursorHidden(!p.is_empty() && p[0] != 0),
        MSG_FILE_BEGIN if p.len() >= 14 => {
            let name_len = u16::from_be_bytes([p[12], p[13]]) as usize;
            let name_end = (14 + name_len).min(p.len());
            ClientMessage::FileBegin {
                id: u32_at(0),
                size: u64::from_be_bytes(p[4..12].try_into().unwrap()),
                name: String::from_utf8_lossy(&p[14..name_end]).into_owned(),
            }
        }
        MSG_FILE_DATA if p.len() >= 4 => ClientMessage::FileData {
            id: u32_at(0),
            data: p[4..].to_vec(),
        },
        MSG_FILE_END if p.len() >= 5 => ClientMessage::FileEnd {
            id: u32_at(0),
            ok: p[4] == 0,
        },
        other => ClientMessage::Unknown(other),
    })
}

fn read_u8(r: &mut impl Read) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{away, CursorShape, CursorUpdate};

    fn cursor(away: u8, shape: Option<CursorShape>) -> CursorUpdate {
        CursorUpdate {
            x: 1.25,
            y: 0.5,
            visible: true,
            away,
            dragging: false,
            source_width: 2560,
            shape,
            image: None,
        }
    }

    /// MSG_CURSOR 的 `away` 字节排在最后，位置可以越过 1.0。
    ///
    /// 这两个性质是同一件事的两半：旧客户端按 shape 之后的位置停手，多余字节
    /// 一律跳过；新客户端才知道那一位是"指针在隔壁屏"（v0.8.0）。
    #[test]
    fn cursor_packet_carries_the_side_after_the_shape() {
        let mut out = Vec::new();
        write_cursor(&mut out, &cursor(away::RIGHT, Some(CursorShape::Arrow))).unwrap();
        assert_eq!(out[0], MSG_CURSOR);
        let payload = &out[5..];
        assert_eq!(payload.len(), 1 + 4 + 4 + 2 + 1 + 1, "flags, x, y, width, shape, away");
        assert_eq!(f32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]), 1.25);
        assert_eq!(payload[0] & (1 << 4), 1 << 4, "bit 4 announces the trailing byte");
        assert_eq!(*payload.last().unwrap(), away::RIGHT);
    }

    /// 指针在本屏时不追加字节：老客户端收到的报文与之前逐字节相同。
    #[test]
    fn cursor_packet_is_unchanged_while_the_pointer_is_here() {
        let mut out = Vec::new();
        write_cursor(&mut out, &cursor(away::HERE, Some(CursorShape::Arrow))).unwrap();
        let payload = &out[5..];
        assert_eq!(payload.len(), 1 + 4 + 4 + 2 + 1);
        assert_eq!(payload[0] & (1 << 4), 0);
    }

    /// PC 客户端拖出画面右缘时会发 >1 的归一化坐标：主机必须保留它，
    /// `move_to()` 才能借 VIRTUALDESK 把指针送进相邻屏（v0.8.0 修复）。
    #[test]
    fn mouse_move_keeps_the_overshoot_that_crosses_a_screen_edge() {
        let mut p = vec![0u8];
        p.extend_from_slice(&1.25f32.to_be_bytes());
        p.extend_from_slice(&(-0.25f32).to_be_bytes());
        let msg = parse_client_payload(MSG_MOUSE, &p).expect("parse");
        match msg {
            ClientMessage::Mouse(MouseEvent::MoveTo { x, y }) => {
                assert!((x - 1.25).abs() < 1e-6, "x={x}");
                assert!((y + 0.25).abs() < 1e-6, "y={y}");
            }
            _ => panic!("wrong message"),
        }

        // 旧客户端的 0..1 行为逐字节不变；明显离谱的值仍被挡住。
        let mut old = vec![0u8];
        old.extend_from_slice(&0.5f32.to_be_bytes());
        old.extend_from_slice(&0.5f32.to_be_bytes());
        match parse_client_payload(MSG_MOUSE, &old).unwrap() {
            ClientMessage::Mouse(MouseEvent::MoveTo { x, y }) => assert_eq!((x, y), (0.5, 0.5)),
            _ => panic!("wrong message"),
        }
        let mut wild = vec![0u8];
        wild.extend_from_slice(&9.0f32.to_be_bytes());
        wild.extend_from_slice(&(-9.0f32).to_be_bytes());
        match parse_client_payload(MSG_MOUSE, &wild).unwrap() {
            ClientMessage::Mouse(MouseEvent::MoveTo { x, y }) => assert_eq!((x, y), (2.0, -1.0)),
            _ => panic!("wrong message"),
        }
    }
}
