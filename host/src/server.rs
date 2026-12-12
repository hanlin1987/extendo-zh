//! Accepts viewers and runs one streaming session per screen at a time.
//!
//! Takeover is screen-scoped: two viewers on *different* screens (one on the
//! primary, one on the secondary) stream side by side; a second viewer asking
//! for a screen that already has a viewer kicks only that screen's current
//! session, leaving every other screen's viewer untouched.

use std::io::{self, BufReader, BufWriter, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::backend::{self, CaptureRequest, CursorUpdate, Frame, Mode, ScreenDesc};
use crate::clipboard::ClipboardSync;
use crate::encoder::VideoEncoder;
use crate::files;
use crate::protocol::{self, ClientMessage};
use crate::scale;
use crate::state::{
    CodecPref, PairingDecision, PairingRequest, SessionCommand, Shared, TrustedDevice, Viewer,
};
use crate::tls::{self, TlsWriter};
use crate::video_udp::VideoSender;
use crate::{adb, discovery};

/// Ask Windows for a 1 ms timer tick so `thread::sleep` in the frame pacer
/// actually wakes near the deadline. The default ~15.6 ms granularity turns a
/// 60 fps (16.7 ms) target into 31 ms wakes — a visible pacing stutter.
///
/// The Media Foundation encoder path already did this inside its own
/// `OnceLock`, but the direct-NVENC path bypasses MF entirely and never got
/// it. Calling it here (idempotent, once per process) covers every codec.
/// Windows restores the default when the process exits.
fn raise_timer_precision() {
    #[cfg(windows)]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let _ = windows::Win32::Media::timeBeginPeriod(1);
            log::debug!("Windows timer precision raised to 1 ms for frame pacing");
        });
    }
    #[cfg(not(windows))]
    {}
}

/// One notch above normal for the two threads that decide how the picture
/// feels: capture, and encode+send.
///
/// At NORMAL a busy desktop (a build, a game, a browser tab playing video)
/// delays both by whole frames, and the delay arrives as a stutter that no
/// bitrate change can fix. `ABOVE_NORMAL` is deliberately not `HIGH`: it wins
/// the scheduling race against background work while everything the user is
/// actually looking at keeps running normally - a streaming tool that starves
/// the desktop it shows would be its own problem.
#[cfg(windows)]
pub(crate) fn raise_thread_priority(what: &str) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    unsafe {
        if let Err(e) = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) {
            log::debug!("could not raise the {what} thread above normal: {e}");
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn raise_thread_priority(_what: &str) {}

/// IPv4-mapped IPv6 (dual-stack sockets) compares equal to plain IPv4.
fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

/// Dual-stack UDP socket for low-latency mouse/touch input, same port as
/// the TCP listener. Datagrams are only honoured while a session is active
/// and only from the connected viewer's address.
fn bind_udp(port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket as S2Socket, SockAddr, Type};
    let socket = S2Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    if let Err(e) = socket.set_only_v6(false) {
        log::debug!("can't disable UDP V6ONLY: {e}");
    }
    let addr = std::net::SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, port, 0, 0);
    socket.bind(&SockAddr::from(addr))?;
    Ok(socket.into())
}

fn spawn_udp_input(shared: Arc<Shared>, port: u16) {
    let socket = match bind_udp(port) {
        Ok(s) => s,
        Err(e) => {
            log::info!("UDP input disabled (can't bind port {port}): {e}");
            return;
        }
    };
    let _ = thread::Builder::new()
        .name("udp-input".into())
        .spawn(move || {
            let mut buf = [0u8; 1500];
            loop {
                let (n, src) = match socket.recv_from(&mut buf) {
                    Ok(v) => v,
                    Err(e) => {
                        log::debug!("udp recv: {e}");
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                // A 16-byte video probe (magic 0x56) from the viewer's video
                // socket punches a NAT hole and reveals the address replies
                // must go to — the TCP peer IP can be wrong behind NAT.
                if n == 16 && buf[0] == 0x56 {
                    *shared.udp_video_probe.lock().unwrap() = Some((src, std::time::Instant::now()));
                    continue;
                }
                let Ok(msg) = protocol::parse_datagram(&buf[..n]) else {
                    continue;
                };
                let guard = shared.udp_input.lock().unwrap();
                let Some(target) = guard.as_ref() else {
                    continue;
                };
                if target.peer != normalize_ip(src.ip()) {
                    continue;
                }
                let mut sink = target.sink.lock().unwrap();
                match msg {
                    ClientMessage::Touch(t) => sink.touch(t),
                    ClientMessage::Mouse(m) => sink.mouse(m),
                    // Keys need reliability; they stay on the TCP stream.
                    _ => {}
                }
            }
        });
}

/// Binds the port and serves viewers on a background thread.
pub fn start(shared: Arc<Shared>) {
    let port = shared.settings().port;
    let identity = match tls::load_identity() {
        Ok(id) => Arc::new(id),
        Err(e) => {
            let msg = format!("无法设置加密：{e:#}");
            log::error!("{msg}");
            shared.update_status(|s| s.server_error = Some(msg));
            return;
        }
    };
    shared.update_status(|s| s.pairing_code = identity.pairing_code());
    discovery::spawn(shared.clone(), port);
    adb::spawn(shared.clone(), port);
    spawn_udp_input(shared.clone(), port);
    crate::autostart::spawn(shared.clone());
    if shared.settings().manage_virtual_display {
        backend::virtual_display_idle();
    }

    thread::Builder::new()
        .name("server".into())
        .spawn(move || serve_forever(shared, identity, port))
        .expect("spawn server thread");
}

/// Binds the viewer port: dual-stack (IPv4 + IPv6) when WiFi is on, so the
/// tablet can also reach it over the internet by IPv6 address or DNS name;
/// localhost-only for USB. Falls back to IPv4-only when IPv6 is unavailable.
fn bind_listener(port: u16, wifi: bool) -> io::Result<TcpListener> {
    if !wifi {
        return TcpListener::bind(("127.0.0.1", port));
    }
    if let Ok(l) = bind_dual_stack(port) {
        return Ok(l);
    }
    TcpListener::bind(("0.0.0.0", port))
}

fn bind_dual_stack(port: u16) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket as S2Socket, SockAddr, Type};
    let socket = S2Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    // Accept IPv4 on the same socket too (IPV6_V6ONLY = false).
    if let Err(e) = socket.set_only_v6(false) {
        log::debug!("can't disable V6ONLY: {e}");
    }
    let addr = std::net::SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, port, 0, 0);
    socket.bind(&SockAddr::from(addr))?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Session ids: one per accepted connection, so two viewers can be told apart
/// in the window, in the logs and in the monitor table.
static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Listens on all interfaces, or only on localhost (USB) when WiFi is off,
/// re-binding when that setting changes.
fn serve_forever(shared: Arc<Shared>, identity: Arc<tls::Identity>, port: u16) {
    let mut bound: Option<(bool, TcpListener)> = None;
    loop {
        let wifi = shared.settings().wifi;
        if bound.as_ref().map(|(w, _)| *w) != Some(wifi) {
            bound = None;
            match bind_listener(port, wifi) {
                Ok(l) => {
                    shared.update_status(|s| s.server_error = None);
                    if wifi {
                        log::info!("waiting for the tablet on port {port} (USB, WiFi and IPv6)");
                    } else {
                        log::info!("waiting for the tablet over USB only (WiFi port closed)");
                    }
                    bound = Some((wifi, l));
                }
                Err(e) => {
                    let msg = if e.kind() == io::ErrorKind::AddrInUse {
                        format!(
                            "TCP 端口 {port} 已被占用。可能是 Extendo 已在运行（请关闭另一个窗口），\
                             或者换一个端口。"
                        )
                    } else {
                        format!("无法监听 TCP 端口 {port}：{e}")
                    };
                    // Log once, not on every retry.
                    if shared.status().server_error.as_deref() != Some(msg.as_str()) {
                        log::error!("{msg}");
                    }
                    shared.update_status(|s| s.server_error = Some(msg));
                    thread::sleep(Duration::from_secs(3));
                    continue;
                }
            }
        }
        let (_, listener) = bound.as_ref().unwrap();
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => {
                log::warn!("accept failed: {e}");
                continue;
            }
        };
        let _ = stream.set_nonblocking(false);
        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        log::info!("connection from {peer}");
        // v0.6.0: one thread per viewer instead of one session at a time, so
        // the second tablet can take the other monitor while the first one
        // streams. Which monitor it gets is decided after the hello, once the
        // client has said what it wants.
        let session = NEXT_SESSION.fetch_add(1, Ordering::Relaxed);
        let thread_shared = shared.clone();
        let thread_identity = identity.clone();
        let thread_peer = peer.clone();
        let spawned = thread::Builder::new()
            .name(format!("session-{session}"))
            .spawn(move || {
                match serve(stream, &thread_shared, &thread_identity, session) {
                    Ok(()) => log::info!("viewer {thread_peer} disconnected"),
                    Err(e) => log::warn!("viewer {thread_peer}: {e:#}"),
                }
                end_session(&thread_shared, session);
            });
        if let Err(e) = spawned {
            log::error!("cannot start a session thread: {e}");
        }
    }
}

/// Reserved screen index meaning "the virtual monitor Extend creates". Real
/// monitors never reach 254, and the virtual display driver is global, so
/// exactly one session may extend at a time.
const EXTEND_SLOT: u8 = 0xFE;

/// Picks the monitor a session will show.
///
/// Takeover is screen-scoped: the chosen screen is always claimed for `session`.
/// If another viewer is already on it, that viewer is kicked first; viewers on
/// every other screen keep streaming untouched.
///
/// `settings_monitor` is the host-side default (`--monitor`), used only when
/// the client said "auto" - a viewer's explicit choice always wins.
fn claim_screen(
    shared: &Shared,
    screens: &[ScreenDesc],
    settings_monitor: Option<&str>,
    requested: u8,
    session: u64,
) -> std::result::Result<u8, u8> {
    if screens.is_empty() {
        // Nothing enumerated to choose from: an RDP session without a usable
        // desktop, or a backend that cannot list monitors. Honour the
        // settings for "auto", but refuse an explicit request - answering
        // with the primary screen when the user asked for the second one is
        // worse than saying it is not there, especially with two viewers
        // where a wrong screen is much harder to notice than a refusal.
        if requested != protocol::SCREEN_AUTO {
            return Err(protocol::DENY_NO_SUCH_SCREEN);
        }
        let want = settings_monitor.and_then(|m| m.parse::<u8>().ok());
        return Ok(want.unwrap_or(0));
    }
    let mut candidates: Vec<u8> = Vec::new();
    match requested {
        protocol::SCREEN_PRIMARY => {
            if let Some(i) = screens.iter().position(|s| s.primary) {
                candidates.push(i as u8);
            }
        }
        protocol::SCREEN_SECONDARY => {
            if let Some(i) = screens.iter().position(|s| !s.primary) {
                candidates.push(i as u8);
            }
        }
        _ => {
            if let Some(i) = settings_monitor.and_then(|m| m.parse::<usize>().ok()) {
                if i < screens.len() {
                    candidates.push(i as u8);
                }
            }
            // Primary first, then everything else in enumeration order.
            candidates.extend(
                screens
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.primary)
                    .map(|(i, _)| i as u8),
            );
            candidates.extend((0..screens.len()).map(|i| i as u8));
        }
    }
    let mut seen: Vec<u8> = Vec::new();
    for c in candidates {
        if seen.contains(&c) {
            continue;
        }
        seen.push(c);
        // Kick whoever already has this screen, then claim it for us. A screen
        // never has to be shared: one client on it at a time, and a new client
        // wins.
        if let Some(owner) = shared.screen_owner(c) {
            kick_session(shared, owner);
        }
        shared.force_take_screen(c, session);
        return Ok(c);
    }
    Err(if requested == protocol::SCREEN_SECONDARY && screens.len() < 2 {
        protocol::DENY_NO_SUCH_SCREEN
    } else {
        protocol::DENY_SCREEN_BUSY
    })
}

/// The monitor list sent to a viewer: size, which one is primary, and which
/// are already taken by somebody else.
fn screen_infos(shared: &Shared, screens: &[ScreenDesc], assigned: u8) -> Vec<protocol::ScreenInfo> {
    screens
        .iter()
        .enumerate()
        .map(|(i, s)| protocol::ScreenInfo {
            width: s.width.min(u16::MAX as u32) as u16,
            height: s.height.min(u16::MAX as u32) as u16,
            primary: s.primary,
            busy: shared.screen_busy(i as u8) && i as u8 != assigned,
        })
        .collect()
}

/// Kicks a single session off the host so a new client can take its screen.
///
/// The old viewer is first asked to leave with `MSG_BYE`, so it does not
/// auto-reconnect and immediately take the screen back. If it is wedged or
/// already dead, its socket is shut down directly. No liveness check and no
/// user prompt: alive or dead, the old connection goes.
fn kick_session(shared: &Shared, old: u64) {
    log::info!("kicking session {old} to hand its screen to a new viewer");
    // Let go of the monitor first: `DuplicateOutput` allows one duplication per
    // screen, and the session we are replacing may be minutes into encoder
    // setup with the duplication still in hand. Closing its socket does not
    // stop the capture thread, this does (v0.8.8).
    shared.halt_capture(old);
    let _ = shared.command_to(Some(old), SessionCommand::Takeover);

    // Give the old session a moment to send BYE and unwind cleanly.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let streams = shared.session_streams.lock().unwrap();
        if !streams.contains_key(&old) {
            break;
        }
        drop(streams);
        thread::sleep(Duration::from_millis(50));
    }

    // Anything still here is dead, wedged, or never got as far as its command
    // thread. Force the socket closed; this also unblocks a stuck TLS write.
    let stream = shared
        .session_streams
        .lock()
        .unwrap()
        .get(&old)
        .and_then(|s| s.try_clone().ok());
    if let Some(stream) = stream {
        let _ = stream.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let streams = shared.session_streams.lock().unwrap();
            if !streams.contains_key(&old) {
                break;
            }
            drop(streams);
            thread::sleep(Duration::from_millis(25));
        }
    }

    // Last resort for a session stuck outside its read loop.
    shared.sessions.lock().unwrap().remove(&old);
    shared.session_streams.lock().unwrap().remove(&old);
    shared.forget_capture(old);
    shared.release_session_screens(old);
    shared.update_status(|s| s.viewers.retain(|v| v.id != old));
}

/// Turns a viewer away with a reason it can show the user.
///
/// v7 reads the deny code out of the handshake reply. A v6 viewer cannot - its
/// parser has a fixed length - so closing without a reply is kinder than a
/// zero-sized "successful" one: the viewer then reports a failed handshake
/// instead of a 0x0 picture that ends a second later.
fn refuse(
    shared: &Shared,
    screens: &[ScreenDesc],
    version: u8,
    deny: u8,
    w: &mut impl Write,
    name: &str,
    why: &str,
) -> Result<()> {
    if version >= 7 {
        let infos = screen_infos(shared, screens, 0xFF);
        protocol::write_server_hello(w, version, 0, 0, 0, &infos, 0xFF, deny, protocol::CODEC_H264)?;
        w.flush()?;
    }
    anyhow::bail!("{name}: {why}")
}

/// Ties a session's resources back up when it ends, whichever way it ended.
fn end_session(shared: &Shared, session: u64) {
    shared.sessions.lock().unwrap().remove(&session);
    shared.session_streams.lock().unwrap().remove(&session);
    shared.forget_capture(session);
    // A kicked session can finish after its replacement has already started.
    // Only the owner of the UDP sink may clear it.
    {
        let mut guard = shared.udp_input.lock().unwrap();
        if guard.as_ref().is_some_and(|u| u.session == session) {
            *guard = None;
        }
    }
    shared.release_session_screens(session);
    shared.update_status(|s| s.viewers.retain(|v| v.id != session));
    recompute_keyboard(shared);
    if shared.settings().manage_virtual_display
        && shared.sessions.lock().unwrap().is_empty()
    {
        backend::virtual_display_idle();
    }
    // 最后一个客户端离开：触发「断开后延迟关闭自动启动的程序」（v0.7.0）。
    // 接管时新会话已占位（sessions 非空），不会误报断开。
    if shared.sessions.lock().unwrap().is_empty() {
        crate::autostart::disconnected();
    }
    shared.changed();
}

/// Decides which session may inject the keyboard.
///
/// The desktop has one keyboard focus, and an injected key lands in whatever
/// window has it - so two senders means characters arriving in the wrong
/// place, with no visible sign until the user reads what they typed. The
/// primary screen's viewer gets the keyboard; when it is gone, the only
/// remaining viewer does, otherwise a tablet alone on the second screen could
/// not type at all.
fn recompute_keyboard(shared: &Shared) {
    let mut owner = None;
    shared.update_status(|s| {
        owner = s
            .viewers
            .iter()
            .find(|v| v.primary)
            .map(|v| v.id)
            .or_else(|| match s.viewers.len() {
                1 => Some(s.viewers[0].id),
                _ => None,
            });
        for v in s.viewers.iter_mut() {
            v.has_keyboard = Some(v.id) == owner;
        }
    });
    *shared.keyboard_owner.lock().unwrap() = owner;
}

/// Writer shared by the video loop, cursor, clipboard and file threads.
#[derive(Clone)]
pub struct Out {
    writer: Arc<Mutex<BufWriter<TlsWriter>>>,
    /// The viewer can't parse anything before the server hello.
    ready: Arc<AtomicBool>,
    /// 上一次成功把密文交给内核的时刻，单位毫秒、相对 `started`。
    /// 看门狗只认这个：写线程被一条死链卡住时它不会前进（v0.3.39）。
    progress: Arc<AtomicU64>,
    started: Instant,
}

impl Out {
    pub fn send(
        &self,
        f: impl FnOnce(&mut BufWriter<TlsWriter>) -> io::Result<()>,
    ) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.ready.load(Ordering::Acquire) {
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "stream not started",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
        let mut w = self.writer.lock().unwrap();
        f(&mut w)?;
        w.flush()?;
        self.progress
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);
        Ok(())
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// 距离上一次成功写出密文过了多久；一次都没写成过则返回 None
    /// （配对等待期间就是这种状态，此时看门狗不能计时）。
    fn since_last_write(&self) -> Option<Duration> {
        match self.progress.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(
                (self.started.elapsed().as_millis() as u64).saturating_sub(ms),
            )),
        }
    }
}

/// Video the kernel may hold for a slow link. A full buffer blocks the
/// sender, so stale frames get replaced instead of queueing up as delay
/// (WiFi can buffer several seconds of video otherwise). 48 KB is ~96 ms of
/// video at 4 Mbit/s: the most a congested link is ever allowed to hide from
/// the frame pacing loop.
const SEND_BUFFER: usize = 48 * 1024;

/// Lets go of every key and button a session was holding, when the session
/// ends however it ends (v0.8.7).
///
/// A viewer that closes, crashes, loses WiFi or is killed never sends the
/// keyup for whatever it was holding, and the injected keydown stays in the
/// host's keyboard state: Shift means everything types in capitals, Ctrl turns
/// every click into a shortcut, a stuck mouse button drags, a stuck finger
/// swipes - and only a reboot clears it. Doing this in `Drop` rather than at
/// the end of `serve` is deliberate: `serve` has many early `?` returns, and
/// all of them must release too.
struct ReleaseOnExit {
    input: Arc<Mutex<Box<dyn backend::InputSink>>>,
    /// Set by the reader thread once it stops injecting.
    reader_done: Arc<AtomicBool>,
}

impl Drop for ReleaseOnExit {
    fn drop(&mut self) {
        // The reader may be holding the sink for one last event; wait for it
        // to stop, or the release is undone by that event. The socket is
        // already shut down at this point, so this is a handful of
        // milliseconds - the cap only guards against a wedged thread.
        for _ in 0..200 {
            if self.reader_done.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        // Even a panicking session must not leave the keys down: take the lock
        // back from the poison instead of giving up on the release.
        self.input
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .release_all();
    }
}

fn serve(
    stream: TcpStream,
    shared: &Arc<Shared>,
    identity: &tls::Identity,
    session: u64,
) -> Result<()> {
    // Fine timer ticks for the pacer regardless of which encoder wins (MF,
    // NVENC or software). Idempotent across sessions.
    raise_timer_precision();
    // Keep a handle from the moment the connection is accepted. A replacement
    // viewer can always close this socket, even if the old session is stuck in
    // the TLS handshake or before its command thread exists.
    shared
        .session_streams
        .lock()
        .unwrap()
        .insert(session, stream.try_clone()?);
    // 采集开关（v0.8.8）。现在登记，早于挑屏和采集建立：被别的观众端顶掉的
    // 会话常常正卡在「等这块屏幕」的重试里，那时它手里还没有 Capture 对象，
    // 只能靠这个开关叫停，否则它会一直在后台抢屏。
    let capture_running = Arc::new(AtomicBool::new(true));
    shared.register_capture(session, &capture_running);
    stream.set_nodelay(true)?;
    if let Err(e) = socket2::SockRef::from(&stream).set_send_buffer_size(SEND_BUFFER) {
        log::debug!("can't limit the send buffer: {e}");
    }
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    // 握手与配对阶段留一个写超时，推流阶段不要（v0.3.39）。
    //
    // 推流阶段必须是阻塞写：超时之后 rustls 拿不到"到底写进去多少"，任何
    // 重试都会把密文写重，客户端那边就是 `DECRYPTION_FAILED_OR_BAD_RECORD_MAC`
    // （详见 `tls::flush_tls` 的注释）。真死链由会话看门狗关 socket 来终结。
    //
    // 握手这一段还留在同一把监听线程里（`serve` 是串行调用的），一次卡死就
    // 等于所有新连接都排在 backlog 里，所以这里仍然要有个上限；而且这一段
    // 的写只有几十字节，超时即丢弃整条连接，不存在重试，也就不会写坏什么。
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    // 握手用的那个句柄也要单独设一次：Windows 上克隆句柄是否共享 socket 选项
    // 不值得赌，两头都设一定是对的。
    let tls_socket = stream.try_clone()?;
    tls_socket.set_write_timeout(Some(Duration::from_secs(10)))?;
    let (tls_reader, mut tls_writer) =
        tls::accept(tls_socket, identity.config.clone()).context("encryption handshake")?;
    let mut reader = BufReader::new(tls_reader);
    let hello = protocol::read_client_hello(&mut reader).context("handshake")?;
    let name = if hello.name.is_empty() {
        "Android device".to_string()
    } else {
        hello.name.clone()
    };
    // Listening dual-stack means an IPv4 loopback connection shows up as
    // ::ffff:127.0.0.1, which `is_loopback()` alone rejects — and that would
    // put USB mode back behind a pairing prompt.
    let usb = stream
        .peer_addr()
        .map(|a| match a.ip() {
            std::net::IpAddr::V4(v4) => v4.is_loopback(),
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6
                        .to_ipv4_mapped()
                        .map(|v4| v4.is_loopback())
                        .unwrap_or(false)
            }
        })
        .unwrap_or(false);
    authorize(shared, &hello, &name, usb, &stream, &mut tls_writer)?;
    // Takeover is decided per-screen below: a new client kicks only the viewer
    // already on the screen it asked for. Viewers on every other screen keep
    // streaming untouched (one on the primary, one on the secondary at once).
    // 配对结束、要开始推流了：写改成阻塞（v0.3.39，理由见上面的注释）。
    // 三个句柄都清一遍：真正写密文的是 `tls_writer` 里那个克隆。
    stream.set_write_timeout(None)?;
    tls_writer.set_write_timeout(None)?;
    // The device sends nothing while idle. On Windows every socket clone has
    // its own timeout, so clear it on the reader's clone too.
    stream.set_read_timeout(None)?;
    reader.get_ref().set_read_timeout(None)?;
    let settings = shared.settings();
    log::info!(
        "{name}: screen {}x{} @ {} dpi, protocol v{}",
        hello.width,
        hello.height,
        hello.dpi,
        hello.version
    );

    // Which pointer path the two ends agreed on. "Neither" is a bug worth
    // seeing in the log instead of guessing at from a missing arrow (v0.3.26).
    log::info!(
        "{name}: flags 0x{:02x} (pointer overlay {}, pointer channel {})",
        hello.flags,
        hello.flags & protocol::FLAG_CURSOR_OVERLAY != 0,
        hello.flags & protocol::FLAG_CURSOR_CHANNEL != 0
    );

    // The codec preference itself is rebuilt inside stream_video from the
    // same hello flags; logged here only so the negotiation is visible up
    // front (AV1/HEVC requested -> actually answered H.264).
    log::info!(
        "{name}: viewer codec flags: AV1={}, HEVC={}",
        hello.flags & protocol::FLAG_AV1 != 0,
        hello.flags & protocol::FLAG_HEVC != 0
    );

    let fps = if hello.fps > 0 {
        hello.fps as u32
    } else {
        settings.fps
    }
    .clamp(5, 120);
    // v0.3.40：主机这里的码率不再是"默认值"，而是**上限**（0 = 不限制）。
    //
    // 旧语义是"客户端没说才用我的"，可客户端从来不会"没说"——它总是把
    // 自己的开场值（过去硬编码 3000 kbit/s）写进握手包，于是主机这一栏在
    // 实际会话里一次都没生效过，用户无论怎么调都没反应。现在反过来：
    // 客户端的请求是主，主机只负责在它要得太多时往下截，防止把窄带打死。
    let ceiling = settings.bitrate_mbps as u32 * 1_000_000;
    let hello_bitrate = hello.bitrate_kbps as u32 * 1000;

    let scale = settings.scale.clamp(0.25, 4.0);

    // ---- which monitor this session shows (v0.6.0) ----
    //
    // A viewer that named a screen gets exactly that one or a refusal; one
    // that said "auto" (every v6 viewer, and a v7 viewer that did not pick)
    // gets a free monitor, primary first. Nothing here touches a monitor the
    // session did not end up with, so the other screen stays untouched while
    // it has no viewer.
    let screens = backend::screens().unwrap_or_default();
    // A viewer that names a screen is asking for a real monitor on the
    // desktop, which only Mirror provides: Extend would create a fresh
    // virtual one and there would be nothing to choose between. "Auto" - and
    // every v6 viewer - keeps the host's own mode, so a single-viewer setup
    // behaves exactly as before.
    let named = hello.screen != protocol::SCREEN_AUTO;
    let mode = if named {
        Mode::Mirror
    } else {
        settings.mode
    };
    let (mode, screen) = if mode == Mode::Mirror {
        match claim_screen(shared, &screens, settings.monitor.as_deref(), hello.screen, session) {
            Ok(i) => (Mode::Mirror, i),
            // Asked for the secondary screen but the desktop has only one
            // monitor: build a virtual one instead of refusing. This is the
            // "no physical second screen, make one" path; the virtual display
            // is torn down when the last viewer leaves (see end_session).
            Err(protocol::DENY_NO_SUCH_SCREEN) if hello.screen == protocol::SCREEN_SECONDARY => {
                if let Some(owner) = shared.screen_owner(EXTEND_SLOT) {
                    kick_session(shared, owner);
                }
                shared.force_take_screen(EXTEND_SLOT, session);
                (Mode::Extend, u8::MAX)
            }
            Err(deny) => {
                let why = match deny {
                    protocol::DENY_NO_SUCH_SCREEN => "the host has no such monitor",
                    _ => "that monitor already has a viewer",
                };
                return refuse(shared, &screens, hello.version, deny, &mut tls_writer, &name, why);
            }
        }
    } else {
        // Extend builds a virtual monitor, and the virtual display driver is
        // global: two sessions extending at once would fight over it. Takeover
        // is screen-scoped: kick the viewer already on the virtual slot, then
        // claim it for us.
        if let Some(owner) = shared.screen_owner(EXTEND_SLOT) {
            kick_session(shared, owner);
        }
        shared.force_take_screen(EXTEND_SLOT, session);
        (Mode::Extend, u8::MAX)
    };
    let monitor = if screen == u8::MAX {
        settings.monitor.clone()
    } else {
        Some(screen.to_string())
    };
    let req = CaptureRequest {
        mode,
        monitor,
        width: (((hello.width as f32 / scale) as u32).max(320)) & !1,
        height: (((hello.height as f32 / scale) as u32).max(240)) & !1,
        cursor_overlay: hello.flags & protocol::FLAG_CURSOR_OVERLAY != 0,
        cursor_channel: hello.flags & protocol::FLAG_CURSOR_CHANNEL != 0,
        manage_virtual_display: settings.manage_virtual_display,
        fps,
        test_pattern: settings.test_capture,
        stop: Some(capture_running.clone()),
    };
    // A 1080p60 desktop needs several Mbit/s before it stops looking blocky.
    // Roughly 0.083 bit per pixel is where text stops smearing; that is what
    // "auto" (a client that sent 0) starts from. A client that named a number
    // is taken at its word, up to the host's ceiling.
    let quality_floor = ((req.width as u64 * req.height as u64 * fps as u64) / 12)
        .clamp(3_000_000, 60_000_000) as u32;
    let bitrate = if hello_bitrate > 0 {
        if ceiling > 0 {
            hello_bitrate.min(ceiling)
        } else {
            hello_bitrate
        }
    } else if ceiling > 0 {
        quality_floor.min(ceiling)
    } else {
        quality_floor
    }
    .clamp(500_000, 200_000_000);
    log::info!(
        "stream rate: {fps} fps, {} Mbit/s (requested {} Mbit/s, host ceiling {})",
        bitrate / 1_000_000,
        hello_bitrate / 1_000_000,
        if ceiling > 0 {
            format!("{} Mbit/s", ceiling / 1_000_000)
        } else {
            "unlimited".to_string()
        }
    );
    if settings.tablet_size != Some((req.width, req.height)) {
        let mut s = shared.settings.lock().unwrap();
        s.tablet_size = Some((req.width, req.height));
        s.save();
    }
    let mut capture = backend::start(&req)?;
    let frames = capture.frames.clone();
    let input = capture.input.clone();
    // 松键保险：本会话无论怎么结束（正常断开、观看端崩溃、被强杀），
    // 都在退出时把还按着的键、鼠标键、手指放开（v0.8.7）。
    let reader_done = Arc::new(AtomicBool::new(false));
    let _release_on_exit = ReleaseOnExit {
        input: input.clone(),
        reader_done: reader_done.clone(),
    };
    // 登记注入点：退出程序时（会话线程来不及跑自己的收尾）靠它统一松键。
    shared.register_input(&input);
    // Viewer's "hide the baked pointer" switch (touch mode); the reader thread
    // below flips it on MSG_CURSOR_HIDDEN.
    let cursor_hidden = capture.cursor_hidden.clone();

    let screen_desc = screens.get(screen as usize);
    let primary = screen_desc.is_some_and(|s| s.primary);
    let screen_name = match screen_desc {
        Some(sc) if sc.width > 0 => format!("{}x{}", sc.width, sc.height),
        Some(_) => format!("monitor {screen}"),
        None if screen == u8::MAX => "virtual monitor".to_string(),
        None => format!("monitor {screen}"),
    };
    // 第一个客户端连上：触发「客户端连上时自动启动」（v0.7.0）。接管场景
    // （旧客户端还挂在列表里）不触发——程序多半还在跑，靠进程检测兜底。
    let first_viewer = shared.status().viewers.is_empty();
    shared.update_status(|s| {
        s.viewers.push(Viewer {
            id: session,
            name: name.clone(),
            address: stream
                .peer_addr()
                .map(|a| a.ip().to_string())
                .unwrap_or_default(),
            usb,
            screen,
            screen_name: screen_name.clone(),
            primary,
            ..Default::default()
        })
    });
    if first_viewer {
        crate::autostart::connected();
    }
    recompute_keyboard(shared);
    log::info!(
        "{name}: showing {screen_name}{}{}",
        if primary { " (primary)" } else { "" },
        if screen == u8::MAX { " (extended)" } else { "" }
    );

    let out = Out {
        writer: Arc::new(Mutex::new(BufWriter::with_capacity(64 * 1024, tls_writer))),
        ready: Arc::new(AtomicBool::new(false)),
        progress: Arc::new(AtomicU64::new(0)),
        started: Instant::now(),
    };
    let closed = Arc::new(AtomicBool::new(false));
    // 会话看门狗（v0.3.39）。写改成阻塞之后，一条静默死链能让写线程永远卡在
    // `send` 里：TCP 不会自己报错（对端拔电、WiFi 掉出覆盖范围都不会发 RST），
    // 而"一个会话一次只服务一个客户端"意味着新连接只能排在 backlog 里等。
    // 每秒钟检查一次"上一次成功写出密文是多久以前"，超过时限就关 socket，
    // 阻塞的写立刻报错、会话收尾、backlog 里的新连接被接进来。
    //
    // v0.3.41 从八秒放到二十秒。八秒的取法在 0.3.39 是"比客户端的六秒读超时
    // 晚一点"，可真实链路上一次 TCP 重传退避就能安静 3–7 秒（WiFi 掉一下、
    // 邻居路由重选、蓝牙共存抢时隙），八秒把它判成断线，于是每抖一次就
    // 拆一次会话：客户端那边 `EOFException` / `Connection reset` 轮流出现，
    // 用户看到的是"一直在重连"。二十秒只兜住真正死掉的连接，抖动交给 TCP
    // 自己重传。
    {
        const WRITE_WATCHDOG: Duration = Duration::from_secs(20);
        let out = out.clone();
        let closed = closed.clone();
        let stream = stream.try_clone()?;
        thread::Builder::new()
            .name("session-watchdog".into())
            .spawn(move || {
                // 从"这一侧开始推流"算起，不是从 accept 算起：新客户端要在电脑上
                // 点同意，用户可能离开好几分钟，那段时间一个字节都不发是正常的。
                let mut ready_since: Option<Instant> = None;
                loop {
                    thread::sleep(Duration::from_millis(500));
                    if closed.load(Ordering::Relaxed) {
                        break;
                    }
                    if !out.is_ready() {
                        ready_since = None;
                        continue;
                    }
                    let begun = *ready_since.get_or_insert_with(Instant::now);
                    let stalled = out.since_last_write().unwrap_or_else(|| begun.elapsed());
                    if stalled >= WRITE_WATCHDOG {
                        log::warn!(
                            "no byte reached the viewer for {:.1}s: the link is gone, closing the session",
                            stalled.as_secs_f64()
                        );
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                }
            })?;
    }
    let keyframe = Arc::new(AtomicBool::new(true));
    // Live stream rate the viewer may adjust (MSG_TUNE): its decoder knows
    // what it can keep up with far better than the initial hello does.
    let tune_fps = Arc::new(AtomicU32::new(fps));
    let tune_bitrate = Arc::new(AtomicU32::new(bitrate));

    // Clipboard: PC -> device from the polling thread; device -> PC below.
    let clipboard = if settings.clipboard && hello.flags & protocol::FLAG_CLIPBOARD != 0 {
        let out = out.clone();
        ClipboardSync::start(move |text| {
            log::debug!("clipboard -> device ({} chars)", text.len());
            let _ = out.send(|w| protocol::write_clipboard(w, &text));
        })
    } else {
        None
    };

    // Mouse/touch input over UDP: low latency, fire and forget, gated on
    // USB (wired links don't need a second channel) and the WiFi setting.
    //
    // There is a single UDP input sink, so only the session that owns the
    // keyboard takes it: the second screen's viewer sends its touch over TCP
    // instead. That costs a few milliseconds on a tap, and it keeps the whole
    // datagram path - one slot, one peer address - exactly as it was.
    let udp_port = if (if shared.settings().udp_loopback {
        true
    } else {
        !usb
    }) && shared.settings().wifi
        && hello.flags & protocol::FLAG_UDP_INPUT != 0
        && (primary || screen == u8::MAX)
    {
        shared.settings().port
    } else {
        0
    };
    // v0.3.11: TCP is the only video path again. UDP is still implemented
    // behind FLAG_UDP_VIDEO (an escape hatch for experiments), but nothing
    // advertises that flag any more, so a session never builds a sender, never
    // opens the probe thread and never touches the datagram pacer.
    //
    // Why it went back: a lost datagram costs a *reference* frame. Every frame
    // after it predicts from something the decoder never received, so the
    // picture breaks and stays broken until the next IDR - and WiFi does not
    // lose one packet, it loses a burst when the driver queue overflows. TCP
    // cannot deliver an illegal bitstream: a frame either arrives whole and in
    // order, or the send blocks and the loss happens *before* the encoder
    // (where it is harmless, the stream just skips a picture).
    let video_udp: Option<VideoSender> = if usb || hello.flags & protocol::FLAG_UDP_VIDEO == 0 {
        None
    } else {
        Some(VideoSender::new())
    };

    // Watch for a video probe from the viewer. Its datagram's source address
    // is the only trustworthy return path when a NAT sits between the two
    // ends (emulators, symmetric NAT): the TCP peer IP can't be replied to.
    if let Some(v) = &video_udp {
        let shared = shared.clone();
        let keyframe = keyframe.clone();
        let video_udp = v.clone();
        let peer_ip = stream.peer_addr().ok().map(|a| normalize_ip(a.ip()));
        let _ = thread::Builder::new()
            .name("udp-video-probe".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                let started = Instant::now();
                let mut applied: Option<std::net::SocketAddr> = None;
                while Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(150));
                    let probe = shared.udp_video_probe.lock().unwrap().clone();
                    if let Some((addr, at)) = probe {
                        // `udp_video_probe` is shared across sessions: a probe
                        // from the *previous* session (a socket the tablet has
                        // long closed) is still "fresh" here and would point
                        // this session's video at a dead port for up to 10 s.
                        if at < started || at.elapsed() > Duration::from_secs(10) {
                            continue;
                        }
                        let ip_ok = peer_ip
                            .map(|p| {
                                normalize_ip(addr.ip()) == p
                                    || (addr.ip().is_loopback() && p.is_loopback())
                            })
                            .unwrap_or(false);
                        if !ip_ok {
                            continue;
                        }
                        let addr = std::net::SocketAddr::new(normalize_ip(addr.ip()), addr.port());
                        if applied != Some(addr) {
                            let fresh = video_udp.target().is_none();
                            video_udp.set_target_probe(addr.ip(), addr.port());
                            // Only a *new* target needs a keyframe: the stream
                            // has to restart cleanly at the switch point.
                            // Re-asserting the same target every 150 ms (the
                            // viewer's probe stays fresh for 10 s) used to
                            // request an IDR each time, and every IDR rebuilt
                            // the encoder -> every rebuild sent a resize ->
                            // the viewer rebuilt its decoder -> it asked for
                            // another keyframe. That loop was the stutter.
                            if fresh {
                                keyframe.store(true, Ordering::Relaxed);
                            }
                            applied = Some(addr);
                            log::info!("UDP video target learned from a probe: {addr}");
                        } else {
                            return; // our probe target is already live
                        }
                    } else if video_udp.has_target() && video_udp.from_probe() {
                        // A probe target is already live and no fresh probe
                        // says otherwise.
                        return;
                    }
                }
            });
    }

    // Reader: input, keyframe requests, clipboard and files from the device.
    {
        let keyframe = keyframe.clone();
        let closed = closed.clone();
        let reader_done = reader_done.clone();
        let input = input.clone();
        let video_udp = video_udp.clone();
        let tune_fps = tune_fps.clone();
        let tune_bitrate = tune_bitrate.clone();
        let peer_ip = stream.peer_addr().map(|a| normalize_ip(a.ip())).ok();
        let key_shared = shared.clone();
        let mut incoming = files::Incoming::new(shared.clone(), settings.save_dir.clone());
        thread::Builder::new()
            .name("client-reader".into())
            .spawn(move || {
                loop {
                    match protocol::read_client_message(&mut reader) {
                        Ok(ClientMessage::Touch(t)) => input.lock().unwrap().touch(t),
                        Ok(ClientMessage::Mouse(m)) => input.lock().unwrap().mouse(m),
                        Ok(ClientMessage::Key { keysym, pressed }) => {
                            // A key lands in whatever window has the focus, so
                            // only the session that owns the keyboard may send
                            // one (v0.6.0). Dropping it here needs no client
                            // cooperation: the viewer keeps sending, the host
                            // decides.
                            if *key_shared.keyboard_owner.lock().unwrap() == Some(session) {
                                input.lock().unwrap().key(keysym, pressed)
                            }
                        }
                        Ok(ClientMessage::KeyframeRequest) => {
                            keyframe.store(true, Ordering::Relaxed);
                            log::info!("viewer requested a keyframe");
                        }
                        Ok(ClientMessage::Tune { fps, bitrate_kbps }) => {
                            // The viewer measured what its decoder can take;
                            // follow it (clamped the same way the hello is).
                            let fps = (fps as u32).clamp(5, 120);
                            let kbps = bitrate_kbps.clamp(500, 200_000);
                            tune_fps.store(fps, Ordering::Relaxed);
                            tune_bitrate.store(kbps * 1000, Ordering::Relaxed);
                            log::info!("viewer asked for {fps} fps, {kbps} kbit/s");
                        }
                        Ok(ClientMessage::UdpVideo(port)) => {
                            if let Some(v) = &video_udp {
                                if let Some(ip) = peer_ip {
                                    // A probe-learned address reflects the real
                                    // NAT path; the TCP peer IP must not undo it.
                                    if v.from_probe() {
                                        continue;
                                    }
                                    // The TCP frames already sent (and the
                                    // ones still in flight) can't be ordered
                                    // against the UDP ones by the client.
                                    // Restarting the bitstream with an IDR at
                                    // the switch point keeps the decode clean.
                                    let fresh = !v.has_target();
                                    v.set_target(ip, port);
                                    if fresh {
                                        keyframe.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        Ok(ClientMessage::UdpVideoOff) => {
                            if let Some(v) = &video_udp {
                                v.clear_target();
                                // The viewer starts over on TCP: it needs an
                                // IDR, and the switch itself lost a few
                                // frames it will never see.
                                keyframe.store(true, Ordering::Relaxed);
                            }
                        }
                        Ok(ClientMessage::Clipboard(text)) => {
                            if let Some(c) = &clipboard {
                                c.set(text);
                            }
                        }
                        Ok(ClientMessage::CursorHidden(hidden)) => {
                            cursor_hidden.store(hidden, Ordering::Relaxed);
                            log::info!("viewer asked to {} the baked pointer", if hidden { "hide" } else { "show" });
                        }
                        Ok(ClientMessage::FileBegin { id, size, name }) => {
                            incoming.begin(id, size, &name)
                        }
                        Ok(ClientMessage::FileData { id, data }) => incoming.data(id, &data),
                        Ok(ClientMessage::FileEnd { id, ok }) => incoming.end(id, ok),
                        Ok(ClientMessage::Unknown(t)) => log::debug!("ignoring message type {t}"),
                        Err(e) => {
                            if e.kind() != io::ErrorKind::UnexpectedEof {
                                log::info!("device input ended: {e}");
                            }
                            break;
                        }
                    }
                }
                closed.store(true, Ordering::Relaxed);
                // 注入线程到此为止：退出时的松键（ReleaseOnExit）在等这个。
                reader_done.store(true, Ordering::Release);
            })?;
    }

    // Commands from the GUI.
    {
        let (tx, rx) = mpsc::channel();
        shared.sessions.lock().unwrap().insert(session, tx);
        let shared = shared.clone();
        let out = out.clone();
        let stream = stream.try_clone()?;
        thread::Builder::new()
            .name("session-commands".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        SessionCommand::SendFiles(paths) => {
                            files::send(shared.clone(), out.clone(), paths)
                        }
                        SessionCommand::Disconnect => {
                            let _ = stream.shutdown(Shutdown::Both);
                        }
                        // 「断开连接」: the viewer has to *know* this was
                        // deliberate, otherwise its auto-reconnect makes the
                        // button look broken (v0.3.37). Write the BYE through
                        // the shared TLS writer (so it cannot interleave with
                        // a video frame) and half-close the socket: FIN after
                        // the goodbye, no RST that could discard it.
                        SessionCommand::Kick => {
                            let said = out
                                .send(|w| protocol::write_bye(w, protocol::BYE_USER))
                                .is_ok();
                            log::info!(
                                "user disconnected the viewer{}",
                                if said { "" } else { " (the goodbye could not be sent)" }
                            );
                            let _ = stream.shutdown(Shutdown::Write);
                        }
                        SessionCommand::Takeover => {
                            let said = out
                                .send(|w| protocol::write_bye(w, protocol::BYE_TAKEN_OVER))
                                .is_ok();
                            log::info!(
                                "viewer was replaced by a new connection{}",
                                if said { "" } else { " (the goodbye could not be sent)" }
                            );
                            let _ = stream.shutdown(Shutdown::Write);
                        }
                    }
                }
            })?;
    }

    if let Some(cursor_rx) = capture.cursor.take() {
        log::info!("pointer sent separately (drawn by the device)");
        let out = out.clone();
        let closed = closed.clone();
        thread::Builder::new()
            .name("cursor".into())
            .spawn(move || send_cursor_updates(cursor_rx, out, closed))?;
    }

    // Low-latency input over UDP: register the sink now that udp_port and
    // video_udp are known (they were computed before the reader thread).
    if udp_port != 0 {
        *shared.udp_input.lock().unwrap() = Some(crate::state::UdpInput {
            sink: input.clone(),
            peer: stream
                .peer_addr()
                .map(|a| normalize_ip(a.ip()))
                .unwrap_or(IpAddr::from([0, 0, 0, 0])),
            session,
        });
        log::info!("mouse/touch input over UDP port {udp_port}");
    }

    let result = stream_video(
        &frames, &out, &hello, &tune_fps, &tune_bitrate, &keyframe, &closed,
        shared, udp_port, video_udp.as_ref(), &screens, screen,
    );
    let _ = stream.shutdown(Shutdown::Both);
    closed.store(true, Ordering::Relaxed);
    drop(capture);
    result
}

/// USB is always allowed. Over WiFi the tablet must be trusted, or the
/// user allows it in the window while both screens show the same code.
fn authorize(
    shared: &Shared,
    hello: &protocol::ClientHello,
    name: &str,
    usb: bool,
    stream: &TcpStream,
    w: &mut TlsWriter,
) -> Result<()> {
    let trusted = shared
        .settings()
        .trusted_devices
        .iter()
        .any(|d| d.id == hello.device_id);
    if usb || trusted {
        protocol::write_auth(w, protocol::AUTH_OK)?;
        return Ok(());
    }
    let address = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    if !shared.has_gui.load(Ordering::Relaxed) {
        protocol::write_auth(w, protocol::AUTH_DENIED)?;
        anyhow::bail!("{name} ({address}) isn't paired; open the Extendo window to allow it");
    }
    // 新设备仍然要配对；允许配对不代表它能绕过认证。配对通过后会自动
    // 接管当前会话（v0.6.5）。
    log::info!("{name} ({address}) wants to connect; waiting for you to allow it");
    // The window may be closed while Extendo runs in the background.
    crate::background::send(crate::background::Request::Show);
    protocol::write_auth(w, protocol::AUTH_PENDING)?;
    let (tx, rx) = mpsc::channel();
    *shared.pairing_reply.lock().unwrap() = Some(tx);
    shared.update_status(|s| {
        s.pairing = Some(PairingRequest {
            id: hello.device_id.clone(),
            name: name.to_string(),
            address: address.clone(),
        })
    });
    let decision = rx
        .recv_timeout(Duration::from_secs(120))
        .unwrap_or(PairingDecision::Deny);
    shared.update_status(|s| s.pairing = None);
    *shared.pairing_reply.lock().unwrap() = None;
    match decision {
        PairingDecision::Deny => {
            let _ = protocol::write_auth(w, protocol::AUTH_DENIED);
            anyhow::bail!("{name} ({address}) was not allowed");
        }
        PairingDecision::AlwaysAllow => {
            let mut s = shared.settings.lock().unwrap();
            if !s.trusted_devices.iter().any(|d| d.id == hello.device_id) {
                s.trusted_devices.push(TrustedDevice {
                    id: hello.device_id.clone(),
                    name: name.to_string(),
                });
                s.save();
            }
            log::info!("{name} is now trusted");
        }
        PairingDecision::AllowOnce => log::info!("{name} allowed for this connection"),
    }
    protocol::write_auth(w, protocol::AUTH_OK)?;
    Ok(())
}

/// Why the hardware encoder was not used, for the "编码方式" tooltip. Empty
/// when hardware encode is running.
fn hw_failure_note(hw: bool) -> String {
    if hw {
        return String::new();
    }
    #[cfg(windows)]
    {
        crate::hw_encoder::last_error()
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

/// `SMON_CODEC` 仍可用，但现在只是覆盖面板顺序的快捷方式：支持
/// `h264` / `avc` / `hevc` / `h265` / `av1`，也支持 `av1,hevc,h264`。
fn parse_codec_pref(text: &str) -> Option<CodecPref> {
    match text.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" => Some(CodecPref::H264),
        "hevc" | "h265" => Some(CodecPref::Hevc),
        "av1" => Some(CodecPref::Av1),
        _ => None,
    }
}

/// 补齐漏掉的编码并去重，保证串流线程拿到的永远是三种编码的一个排列。
fn normalize_codec_order(order: impl IntoIterator<Item = CodecPref>) -> Vec<CodecPref> {
    let mut out = Vec::with_capacity(CodecPref::ALL.len());
    for c in order {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    for c in CodecPref::ALL {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn stream_video(
    frames: &backend::FrameSlot,
    out: &Out,
    hello: &protocol::ClientHello,
    tune_fps: &AtomicU32,
    tune_bitrate: &AtomicU32,
    keyframe: &AtomicBool,
    closed: &AtomicBool,
    shared: &Shared,
    udp_port: u16,
    video_udp: Option<&VideoSender>,
    screens: &[ScreenDesc],
    screen: u8,
) -> Result<()> {
    raise_thread_priority("video");
    let mut encoder: Option<VideoEncoder> = None;
    let mut last: Option<Frame> = None;
    let started = Instant::now();
    // Codecs this viewer can decode, read straight off its hello flags.
    // Mirrors the list built in client_loop; H.264 is always the floor.
    let want_codecs: Vec<crate::hw_encoder::Codec> = {
        // 面板里拖出来的顺序是默认；SMON_CODEC 仍可临时覆盖，方便不进设置
        // 也能做 A/B。两者都只是"偏好"，不会凭空加上客户端没声明的编码。
        let prefer = std::env::var("SMON_CODEC").unwrap_or_default();
        let order = if prefer.trim().is_empty() {
            normalize_codec_order(shared.settings().codec_order)
        } else {
            let parsed: Vec<CodecPref> = prefer
                .split(|c: char| c == ',' || c == ' ' || c == ';')
                .filter_map(parse_codec_pref)
                .collect();
            if parsed.is_empty() {
                normalize_codec_order(shared.settings().codec_order)
            } else {
                normalize_codec_order(parsed)
            }
        };
        let labels: Vec<&str> = order.iter().map(|c| c.label()).collect();
        log::info!("codec preference: {}", labels.join(" > "));

        let mut v = Vec::with_capacity(order.len());
        for pref in order {
            match pref {
                CodecPref::H264 => v.push(crate::hw_encoder::Codec::H264),
                CodecPref::Hevc => {
                    if hello.flags & protocol::FLAG_HEVC != 0 {
                        v.push(crate::hw_encoder::Codec::H265);
                    }
                }
                CodecPref::Av1 => {
                    if hello.flags & protocol::FLAG_AV1 != 0 {
                        v.push(crate::hw_encoder::Codec::Av1);
                    }
                }
            }
        }
        // H.264 是协议保底：老客户端可能一个增强编码都没声明。
        if !v.contains(&crate::hw_encoder::Codec::H264) {
            v.push(crate::hw_encoder::Codec::H264);
        }
        v
    };
    // The viewer's number is a budget on the wire. UDP video had to hold 20%
    // of it back for Reed-Solomon parity shards; TCP carries the encoder's
    // output verbatim, so the whole budget now buys picture instead of
    // redundancy - a free 25% of quality over v0.3.10.
    let wire_to_encode = |wire: u32| wire.max(400_000);
    // The size the viewer has been told about. A rebuild that keeps the same
    // geometry must stay silent: a resize makes the viewer drop a healthy
    // decoder and ask for a keyframe, which is the loop that caused stutter.
    let mut announced: Option<(u32, u32)> = None;
    // Frame pacing follows the live tunables so the viewer can slow the
    // stream down (or speed it up) without reconnecting.
    let mut next_due = Instant::now();
    // Where the *pictures* are put on the wire, two strategies (v0.7.4):
    //
    //   * `fixed` - the old absolute clock: `next_due += frame_interval`, and a
    //     picture that arrives just after a tick waits for the next one. The
    //     wait averages half a frame (8 ms at 30 fps, 17 ms at 60) and is pure
    //     added latency: the desktop had already changed when the loop went to
    //     sleep.
    //   * `capture` (default) - encode the moment a picture lands, throttled to
    //     at most one encode per frame interval. Same average frame rate on a
    //     moving desktop, but the phase is set by capture, so the picture that
    //     comes out is the one that just happened.
    //
    // `SMON_PACE=fixed` restores the old clock for an A/B: the only thing it
    // buys is perfectly even frame spacing, which some viewers like and which
    // costs latency nobody can see a benefit from.
    let pace_capture = std::env::var("SMON_PACE")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "fixed" | "clock" | "off" | "0"))
        .unwrap_or(true);
    // Start of the previous encode. Only used by capture pacing, as the gate
    // that keeps a 60 Hz desktop from being encoded at 60 fps when the viewer
    // asked for 30.
    let mut last_encode_at: Option<Instant> = None;
    log::info!(
        "frame pacing: {}",
        if pace_capture {
            "capture-driven (SMON_PACE=fixed restores the old clock)"
        } else {
            "fixed clock"
        }
    );
    let mut enc_params: Option<(u32, u32)> = None;
    let mut stats = Stats::default();
    // TCP video (v0.3.11): an unchanged desktop must not keep the link busy.
    // One duplicate a second is enough to feed the viewer's watchdog and to
    // advance the encoder's GOP; anything more is bandwidth the user needs the
    // moment they actually move the mouse.
    let tcp_video = video_udp.is_none();
    let idle_heartbeat = Duration::from_secs(1);
    /// 采集节拍下等待一帧的最长时间：只是为了让循环能看见会话关闭和心跳，
    /// 不是节流。真实帧间隔由上一帧编码时刻 + 目标帧率决定。
    const CAPTURE_WAIT: Duration = Duration::from_millis(200);
    let mut last_picture_at = Instant::now();
    // While the stream runs on the software encoder, probe for a hardware one
    // now and then: NVENC sessions are transiently exhausted (a game, OBS, a
    // browser tab), and waiting for a reconnect to get hardware back is silly.
    let mut last_hw_probe = Instant::now();
    // v0.3.12 introduced a stall penalty here; v0.3.13 moves the ordinary
    // rate control to the viewer, which now receives the measured write cost
    // in every rate report and adjusts with far finer granularity. This stays
    // as a last line of defence only: a write this slow means the send buffer is
    // full and the link is queueing, so cutting the rate is worth the quality
    // hit even if the viewer has not reacted yet (the 1 s write timeout that
    // used to end the session here is gone as of v0.3.39; the session watchdog
    // now waits twenty seconds).
    // 只有真正的"写不出去"才值得砍码率，而且不能砍在开场的那个 IDR 上
    // （v0.3.41）。
    //
    // 600 ms 太敏感：会话一开始必须发一个 IDR，它天生比平均帧大三五倍，
    // 在一条刚好够用的链路上必然写超过 600 ms——于是每一局开场都先自己
    // 砍一刀（日志里 `video send stalled 2634 ms` 就是这么来的），画面
    // 一上来就掉到 60% 再慢慢爬。1200 ms 才说明是真的堵住了：正常帧的
    // 写耗时是几毫秒，125 KiB 的 IDR 在 10 Mbit/s 上也不过 100 ms。
    const SEND_STALL: Duration = Duration::from_millis(1200);
    const CONG_MIN_STEP: Duration = Duration::from_secs(10);
    const CONG_MAX_DROPS: u32 = 2;
    const CONG_RECOVER_AFTER: Duration = Duration::from_secs(20);
    let mut cong_scale = 1.0f64;
    let mut cong_drops = 0u32;
    let mut last_cong_at: Option<Instant> = None;
    // Rolling two-second window of write cost, reported to the viewer.
    let mut rate_report_at = Instant::now();
    let mut send_window_took = Duration::ZERO;
    let mut send_window_frames = 0u32;

    while !closed.load(Ordering::Relaxed) {
        let fps = tune_fps.load(Ordering::Relaxed).clamp(5, 120);
        let bitrate = tune_bitrate.load(Ordering::Relaxed).clamp(500_000, 200_000_000);
        let frame_interval = Duration::from_secs_f64(1.0 / fps as f64);
        // A viewer-side rate change needs a fresh encoder (x264/MF take the
        // target rate at open time) and a keyframe to start clean.
        if enc_params.is_some_and(|p| p != (fps, bitrate)) {
            log::info!(
                "viewer retuned the stream: {fps} fps, {} kbit/s",
                bitrate / 1000
            );
            // The viewer lowered its own ask: it has already seen whatever we
            // saw, so the stall penalty is no longer needed on top of it.
            // Raising the ask keeps the penalty - otherwise the next burst
            // would arrive at a link that has not recovered yet.
            if enc_params.is_some_and(|p| bitrate < p.1) {
                cong_scale = 1.0;
                cong_drops = 0;
            }
            // Hardware encoders accept a live retune; only fall back to a
            // teardown when the backend can't (software).
            let retuned = encoder
                .as_mut()
                .map(|e| e.set_rate(fps, wire_to_encode((bitrate as f64 * cong_scale) as u32)))
                .unwrap_or(false);
            if retuned {
                enc_params = Some((fps, bitrate));
            } else {
                encoder = None;
                // Only a fresh encoder needs a clean start. Forcing an IDR on
                // every rate step made each increase cost a 100 KiB burst -
                // and that burst is what lost the packets the controller was
                // reacting to.
                keyframe.store(true, Ordering::Relaxed);
            }
            if out.is_ready() {
                let mut writer = out.writer.lock().unwrap();
                let _ = protocol::write_rate(
                    &mut *writer,
                    fps as u16,
                    (bitrate as f64 * cong_scale) as u32 / 1000,
                    avg_send_ms(send_window_took, send_window_frames),
                );
                let _ = writer.flush();
            }
            // Keep the datagram pacer in step with the new budget.
            if let Some(v) = video_udp {
                v.set_wire_rate(bitrate);
            }
        }
        // The keyframe "burst" stayed gone in v0.3.11. While the desktop is
        // moving the loop encodes every tick, so the encoder's GOP advances in
        // real time; what changed in v0.3.44 is that a request no longer waits
        // for that boundary to come around.
        //
        // What the burst cost was enormous: while it ran (up to 2.6s) the host
        // sent *only* the IDR, so the viewer received nothing, decided the
        // frame was lost, and asked again. Two v0.3.9 logs show the result:
        // "viewer requested a keyframe" every 2-3s and "UDP video: 7 frames /
        // 102 datagrams sent ... in 5s" - the stream spent most of its life
        // with no video in it at all. That is the mosaic.
        //
        // v0.3.44: the request is no longer "satisfied by the stream itself".
        // The GOP is two seconds (v0.3.13 widened it from one, because a
        // 1080p IDR is ~100 KiB = 200 ms of a 4 Mbit/s link and every second
        // flushed the send queue), so a viewer that dropped frames on purpose
        // waited up to two seconds for the IDR it needed. It is now forced on
        // the very next encoded frame, through the input sample only. The
        // request is consumed at the encode below, not here: the pacing
        // between the two points can `continue` without producing a picture,
        // and a flag cleared here would be lost with nothing to show for it.
        // Nothing to do here any more; see the consumption site just before
        // `encode` further down.
        // Frame pacing, TCP edition (v0.3.11). The capture only produces a
        // frame when the desktop changes, so the stream is naturally bursty:
        // a second of nothing, then a damage-driven flood. Two rules keep that
        // from turning into latency:
        //   * a moving desktop is encoded at the target rate, so the encoder's
        //     rate control averages over a known frame rate;
        //   * a still desktop sends ONE heartbeat per second. v0.3.10's rule
        //     (re-encode the last picture every tick) kept the link saturated
        //     with duplicates, and on TCP a saturated link means the writer
        //     blocks - the delay comes straight back, only now it hides in the
        //     kernel instead of the datagram queue.
        // Capture pacing waits a *long* time for a picture (it wakes the moment
        // one lands), so a frame is never held in the slot until the next tick.
        // The 200 ms cap is only there so the loop notices a closed session and
        // the idle heartbeat without help from a frame.
        let take_wait = if pace_capture {
            CAPTURE_WAIT
        } else {
            frame_interval
        };
        let fresh = frames.take(take_wait).map_err(anyhow::Error::msg)?;
        let mut frame = match fresh {
            Some(f) => {
                last_picture_at = Instant::now();
                f
            }
            None => {
                // v0.3.44: a pending keyframe request must not wait for the
                // idle heartbeat. The viewer asking for one has dropped the
                // stream on purpose and is looking at a frozen picture; on a
                // still desktop this branch would otherwise park the request
                // for up to a second before anything was encoded.
                if tcp_video
                    && last_picture_at.elapsed() < idle_heartbeat
                    && !keyframe.load(Ordering::Relaxed)
                {
                    if pace_capture {
                        // `frames.take` already blocked for CAPTURE_WAIT, so
                        // this loop is not spinning; sleeping again would only
                        // push the heartbeat late.
                        next_due = Instant::now();
                        continue;
                    }
                    // Nothing moved and the heartbeat is not due: skip this
                    // tick. Sleep only until the next frame or the heartbeat,
                    // whichever comes first, so a picture captured meanwhile is
                    // never held back by the pacing.
                    next_due += frame_interval;
                    let now = Instant::now();
                    if next_due <= now {
                        next_due = now;
                    }
                    let due = (last_picture_at + idle_heartbeat).min(next_due);
                    let now = Instant::now();
                    if due > now {
                        thread::sleep(due - now);
                    }
                    continue;
                }
                match last.take() {
                    Some(f) => {
                        // Heartbeat: the same picture again, which is a skip
                        // frame of a few hundred bytes on a hardware encoder.
                        last_picture_at = Instant::now();
                        f
                    }
                    None => {
                        // Nothing has ever been captured: wait a beat rather
                        // than spin on an empty slot.
                        stats.idle(shared, screen);
                        next_due = Instant::now() + frame_interval;
                        continue;
                    }
                }
            }
        };
        // Capture pacing: hold the picture back only as long as the target
        // frame rate demands, and then hand over the newest one. Without this
        // gate a 60 Hz desktop would encode 60 frames a second for a viewer
        // that asked for 30; with it the encoder's rate control still sees a
        // known frame rate.
        if pace_capture {
            if let Some(prev) = last_encode_at {
                let gate = prev + frame_interval;
                let now = Instant::now();
                if gate > now {
                    thread::sleep(gate - now);
                    if let Some(newer) = frames.take(Duration::ZERO).map_err(anyhow::Error::msg)? {
                        frame = newer;
                    }
                }
            }
        }
        let t_frame = Instant::now();
        // Never send more pixels than the viewer's decoder accepts.
        let (fw, fh) = scale::fit_size(
            frame.width,
            frame.height,
            hello.width as u32,
            hello.height as u32,
        );
        if (fw, fh) != (frame.width, frame.height) && frame.bgra.is_empty() {
            // The picture arrived as a texture and this stream has to be
            // scaled, which needs pixels. Ask capture for them; the loop goes
            // back to `frames.take` at the top, so this costs one frame rather
            // than spinning.
            if let Some(g) = &frame.gpu {
                g.need_pixels
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            continue;
        }
        let frame = if (fw, fh) != (frame.width, frame.height) {
            scale::resize(&frame, fw, fh)
        } else {
            frame
        };
        // A viewer that lost its decoder asks for a keyframe. Every direct way
        // of serving that has burned us:
        //   * writing CODECAPI on the live MFT (ForceKeyFrame, GOP) freezes
        //     the driver - Intel Quick Sync stops entirely, NVIDIA's encoder
        //     keeps its thread blocked while the rest of the process logs on;
        //   * recreating the MFT churns the D3D device until SetOutputType
        //     fails with 0xC00D6D76 and the session is stuck on software.
        // Since v0.3.10 the encoder runs at the target frame rate all the
        // time, so its one-second GOP arrives on schedule and the request is
        // satisfied by the stream itself.

        let mut rebuild = encoder.as_ref().is_none_or(|e| e.needs_rebuild(&frame));
        if !rebuild
            && encoder.as_ref().is_some_and(|e| !e.is_hw())
            && last_hw_probe.elapsed() >= Duration::from_secs(30)
        {
            last_hw_probe = Instant::now();
            // Throwaway probe: rebuild only when hardware really comes up at
            // this size, so a still-exhausted NVENC costs one try per 30s.
            if let Ok(probe) = VideoEncoder::new(
                frame.width,
                frame.height,
                fps,
                wire_to_encode(bitrate),
                &want_codecs,
                frame.gpu.as_ref().map(|g| g.device.clone()),
            ) {
                if probe.is_hw() {
                    log::info!("a hardware encoder is available again; switching back");
                    rebuild = true;
                }
            }
        }
        if rebuild {
            let e = VideoEncoder::new(
                frame.width,
                frame.height,
                fps,
                wire_to_encode(bitrate),
                &want_codecs,
                frame.gpu.as_ref().map(|g| g.device.clone()),
            );
            let hw = e.as_ref().map(|e| e.is_hw()).unwrap_or(false);
            let e = e?;
            // If this encoder can't take captured textures (software/MFT
            // fallback), tell capture to read the pixels back; otherwise every
            // frame would arrive without pixels and nothing would be encoded.
            if !e.wants_gpu_input() {
                if let Some(g) = &frame.gpu {
                    g.need_pixels
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let (w, h) = e.size();
            // The codec this stream is actually carrying - the viewer picks
            // its decoder from this byte. H.264 is the only guaranteed value;
            // HEVC/AV1 only appear when the GPU can encode them.
            let wire_codec = e.codec().wire();
            {
                let mut writer = out.writer.lock().unwrap();
                if !out.is_ready() {
                    let infos = screen_infos(shared, screens, screen);
                    protocol::write_server_hello(
                        &mut *writer,
                        hello.version,
                        w as u16,
                        h as u16,
                        udp_port,
                        &infos,
                        screen,
                        protocol::DENY_NONE,
                        wire_codec,
                    )?;
                    // v0.5.4: the viewer asked for every route to this PC, not
                    // just the one it dialled. Sent here because this is where
                    // the stream is actually settled - and only once, guarded
                    // by the same `is_ready` flag as the hello.
                    if hello.flags & protocol::FLAG_WANT_ADDRS != 0 {
                        let addrs = crate::net_info::reachable_addresses();
                        let hostname = crate::net_info::host_name();
                        protocol::write_host_addrs(&mut *writer, &hostname, &addrs)?;
                        log::info!(
                            "sent {} address(es) and host name \"{hostname}\" to the viewer",
                            addrs.len()
                        );
                    }
                    out.ready.store(true, Ordering::Release);
                    announced = Some((w, h));
                } else if announced != Some((w, h)) {
                    // Only a real geometry change may cost the viewer its
                    // decoder; re-announcing an unchanged size did exactly
                    // that on every encoder rebuild.
                    protocol::write_resize(&mut *writer, w as u16, h as u16)?;
                    announced = Some((w, h));
                }
                // Tell the viewer what the encoder is really doing: its rate
                // controller needs a fact, not a guess (see MSG_RATE).
                protocol::write_rate(
                    &mut *writer,
                    fps as u16,
                    (bitrate as f64 * cong_scale) as u32 / 1000,
                    avg_send_ms(send_window_took, send_window_frames),
                )?;
                // The hello (and every resize) must leave now: when video
                // goes over UDP nothing else flushes this buffer, and the
                // client would wait for the hello forever.
                writer.flush()?;
            }
            log::info!(
                "streaming {w}x{h} at up to {fps} fps, {} Mbit/s on the wire ({} Mbit/s encoded), {}",
                bitrate / 1_000_000,
                wire_to_encode(bitrate) / 1_000_000,
                if hw { "hardware encode" } else { "software encode" }
            );
            if let Some(v) = video_udp {
                v.set_wire_rate(bitrate);
            }
            shared.update_status(|s| {
                if let Some(v) = s.viewers.iter_mut().find(|v| v.screen == screen) {
                    v.width = w;
                    v.height = h;
                    v.hw = hw;
                    v.hw_note = hw_failure_note(hw);
                    v.codec = format!("{:?}", e.codec());
                    v.encoder_name = e.encoder_name();
                }
            });
            encoder = Some(e);
            enc_params = Some((fps, bitrate));
        }
        // v0.3.44: consume the keyframe request here, where a picture is
        // actually about to be produced. A hardware encoder forces the IDR by
        // marking the input sample (never by touching the live MFT), a
        // software one by its pending-IDR flag.
        let want_idr = keyframe.swap(false, Ordering::Relaxed);
        if want_idr {
            if let Some(e) = encoder.as_mut() {
                if !e.is_hw() {
                    e.request_keyframe();
                }
            }
            log::info!("viewer requested a keyframe; forcing an IDR on this frame");
        }
        let t_encode = Instant::now();
        last_encode_at = Some(t_encode);
        let enc = encoder.as_mut().unwrap();
        let data = match enc.encode(&frame, want_idr) {
            Ok(d) => d,
            Err(e) => {
                // A broken hardware encoder shouldn't kill the stream.
                if enc.is_hw() {
                    log::warn!("hardware encoder failed ({e:#}); switching to software");
                    encoder = Some(VideoEncoder::new_sw(
                        frame.width,
                        frame.height,
                        fps,
                        wire_to_encode(bitrate),
                    )?);
                    shared.update_status(|s| {
                        if let Some(v) = s.viewers.iter_mut().find(|v| v.screen == screen) {
                            v.hw = false;
                            v.hw_note = hw_failure_note(false);
                            v.codec = "H264".to_string();
                            v.encoder_name = "openh264".to_string();
                        }
                    });
                    keyframe.store(true, Ordering::Relaxed);
                    continue;
                }
                return Err(e);
            }
        };
        let t_send = Instant::now();
        // Every encoded picture leaves. v0.3.10 dropped the "while chasing an
        // IDR send only the IDR" rule: with the loop now running at a constant
        // frame rate there is no chase, and that rule was what left viewers
        // with seconds of no video per keyframe request.
        if crate::encoder::has_idr(&data) {
            log::debug!("keyframe: natural IDR ({} KiB)", data.len() / 1024);
        }
        let mut sent = false;
        if !data.is_empty() {
            let pts = started.elapsed().as_micros() as u64;
            // v0.3.5, Sunshine-style: a viewer that advertised UDP video gets
            // video ONLY over UDP (Reed-Solomon parity repairs the losses,
            // the viewer's loss feedback retunes the bitrate). Until its
            // receive port is known the VideoSender holds the first frame —
            // the stream starts at a keyframe, so nothing is lost by
            // waiting. Legacy viewers (PC客户端) and USB keep the TCP video
            // path they have always used.
            //
            // v0.3.9: a viewer whose network never delivered a single
            // datagram (mobile data, a UDP-blocking NAT) asks for TCP video
            // with MSG_UDP_VIDEO_OFF instead of sitting on a black screen.
            let udp_only = udp_port != 0 && hello.flags & protocol::FLAG_UDP_VIDEO != 0;
            let mut tcp = !udp_only;
            match video_udp {
                Some(v) if !v.tcp_fallback() => {
                    v.send(&data);
                    // Legacy viewer: TCP carries the stream until (and
                    // unless) the viewer ever reports a UDP receive port.
                    if !udp_only && !v.has_target() {
                        tcp = true;
                    }
                }
                _ => tcp = true,
            }
            if tcp {
                out.send(|w| protocol::write_video(w, pts, &data))?;
                // v0.3.13: measure, then report. The viewer cannot see this
                // number from its side, and it is the only congestion signal
                // TCP provides, so the host is the one that has to publish it.
                let took = t_send.elapsed();
                send_window_took += took;
                send_window_frames += 1;
                // Emergency cut only: the write timeout is 1 s, so a frame
                // this slow means the session is about to be torn down and a
                // quality hit now is better than a reconnect.
                if took > SEND_STALL
                    && cong_drops < CONG_MAX_DROPS
                    && last_cong_at.is_none_or(|t| t.elapsed() >= CONG_MIN_STEP)
                {
                    cong_drops += 1;
                    last_cong_at = Some(Instant::now());
                    cong_scale *= 0.7;
                    let tuned = (bitrate as f64 * cong_scale) as u32;
                    log::warn!(
                        "video send stalled {:.0} ms: cutting to {} kbit/s (step {}/{})",
                        took.as_secs_f64() * 1e3,
                        tuned / 1000,
                        cong_drops,
                        CONG_MAX_DROPS,
                    );
                    if let Some(e) = encoder.as_mut() {
                        // enc_params deliberately stays put: this is our own
                        // decision, not a viewer retune, so the next tick must
                        // not tear the encoder down (and force an IDR) over it.
                        e.set_rate(fps, wire_to_encode(tuned));
                    }
                }
            }
            sent = true;
        }
        // v0.3.13: every two seconds the viewer gets the real numbers - the
        // rate the encoder is actually running at, and how long a socket
        // write really takes. It used to be sent only on a retune, so the
        // viewer's controller was flying blind for the whole session.
        if out.is_ready() && rate_report_at.elapsed() >= Duration::from_secs(2) {
            rate_report_at = Instant::now();
            let avg_ms = avg_send_ms(send_window_took, send_window_frames);
            send_window_took = Duration::ZERO;
            send_window_frames = 0;
            // Cheap writes for a long stretch mean the link is not saturated
            // any more: give the emergency cut back rather than staying
            // crippled for the rest of the session.
            if cong_scale < 1.0
                && avg_ms < 40
                && last_cong_at.is_some_and(|t| t.elapsed() >= CONG_RECOVER_AFTER)
            {
                cong_scale = (cong_scale * 1.25).min(1.0);
                cong_drops = 0;
                let restored = (bitrate as f64 * cong_scale) as u32;
                log::info!(
                    "the link has been clean for a while; encoding {} kbit/s again",
                    restored / 1000
                );
                if let Some(e) = encoder.as_mut() {
                    e.set_rate(fps, wire_to_encode(restored));
                }
            }
            let mut writer = out.writer.lock().unwrap();
            let _ = protocol::write_rate(
                &mut *writer,
                fps as u16,
                (bitrate as f64 * cong_scale) as u32 / 1000,
                avg_ms,
            );
            let _ = writer.flush();
        }
        stats.add(
            t_frame,
            t_encode,
            t_send,
            if sent { data.len() } else { 0 },
            shared,
            screen,
        );
        last = Some(frame);

        // Pace to the frame rate; newer frames overwrite older ones meanwhile.
        // Capture pacing has nothing to wait for here: the next `frames.take`
        // blocks until a picture lands, and the gate above keeps the rate.
        if !pace_capture {
            next_due += frame_interval;
            let now = Instant::now();
            if next_due > now {
                thread::sleep(next_due - now);
            } else {
                next_due = now;
            }
        }
    }
    Ok(())
}

/// 指针最快 8 毫秒一条（125 条/秒）。
///
/// 采集侧按采样频率把光标位置推进来，实测能到每秒三四百条。那意味着每秒
/// 三四百个独立 TLS 记录 + 三四百次 flush，在 WiFi 上就是三四百个小包，
/// 而且几乎与视频同频地抢那把写锁、把 48 KB 发送缓冲填得比视频还快 ——
/// 抖动的瞬间最容易撞上的就是这条路径（v0.3.39）。60 帧的画面和人的眼睛
/// 都用不上比这更密的指针位置：位置更新按这个间隔合并，可见性、拖动状态、
/// 形状变化照旧立刻发。
const CURSOR_MIN_GAP: Duration = Duration::from_millis(8);

/// Forwards pointer updates as soon as they arrive, merging any backlog so a
/// slow link never queues up stale positions.
fn send_cursor_updates(rx: mpsc::Receiver<CursorUpdate>, out: Out, closed: Arc<AtomicBool>) {
    use mpsc::RecvTimeoutError;
    // Keep a newer position but never lose an image that wasn't sent yet.
    fn merge(pending: &mut Option<CursorUpdate>, newer: CursorUpdate) {
        let image = newer
            .image
            .clone()
            .or_else(|| pending.take().and_then(|p| p.image));
        *pending = Some(CursorUpdate { image, ..newer });
    }
    let mut pending: Option<CursorUpdate> = None;
    // 上一条真正发出去的状态：位置 + (可见, 拖动, 形状)。
    let mut sent_spot: Option<(f32, f32)> = None;
    let mut sent_state: Option<(bool, bool, Option<backend::CursorShape>, u8)> = None;
    let mut sent_at: Option<Instant> = None;
    while !closed.load(Ordering::Relaxed) {
        // 有位置更新在等，就只等到"距上一条够 8 毫秒"；否则慢等 50 毫秒。
        let wait = match (&pending, sent_at) {
            (Some(_), Some(t)) => CURSOR_MIN_GAP.saturating_sub(t.elapsed()),
            _ => Duration::from_millis(50),
        };
        match rx.recv_timeout(wait) {
            Ok(newer) => {
                merge(&mut pending, newer);
                while let Ok(newer) = rx.try_recv() {
                    merge(&mut pending, newer);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if !out.is_ready() {
            continue;
        }
        let Some(update) = pending.as_ref() else {
            continue;
        };
        // 形状/可见性/拖动/跨屏方向变了立刻发；只有位置变才受间隔限制。
        // `away` 必须算进去：它不跟着位置变的时候（比如指针贴着边不动，
        // 但主机换了前台窗口把形状改成"隐藏"）以前会被去重吞掉一条。
        let state = (update.visible, update.dragging, update.shape, update.away);
        let spot = (update.x, update.y);
        let has_image = update.image.is_some();
        let must_send = has_image || sent_state != Some(state);
        if !must_send {
            if sent_spot == Some(spot) {
                // 位置没动：连编码都不必做。
                pending = None;
                continue;
            }
            if sent_at.is_some_and(|t| t.elapsed() < CURSOR_MIN_GAP) {
                // 留到下一轮，`wait` 会正好补足剩下的那几毫秒。
                continue;
            }
        }
        let update = pending.take().expect("checked above");
        if out.send(|w| protocol::write_cursor(w, &update)).is_err() {
            break;
        }
        sent_at = Some(Instant::now());
        sent_spot = Some((update.x, update.y));
        sent_state = Some(state);
    }
}

/// Mean socket-write cost per frame, in whole milliseconds. Clamped so it
/// always fits the u16 the rate report carries.
fn avg_send_ms(took: Duration, frames: u32) -> u16 {
    if frames == 0 {
        return 0;
    }
    (took.as_secs_f64() * 1e3 / frames as f64).min(u16::MAX as f64) as u16
}

/// Per-stage timings: shown in the GUI and, with RUST_LOG=debug, logged.
#[derive(Default)]
struct Stats {
    since: Option<Instant>,
    /// Throttles the info-level progress line (the GUI still updates 1/s).
    last_log: Option<Instant>,
    frames: u32,
    bytes: usize,
    scale: Duration,
    encode: Duration,
    send: Duration,
}

impl Stats {
    fn add(
        &mut self,
        frame: Instant,
        encode: Instant,
        send: Instant,
        bytes: usize,
        shared: &Shared,
        screen: u8,
    ) {
        let now = Instant::now();
        self.since.get_or_insert(frame);
        self.frames += 1;
        self.bytes += bytes;
        self.scale += encode - frame;
        self.encode += send - encode;
        self.send += now - send;
        self.report(shared, screen);
    }

    /// Called while nothing changes on screen, so the GUI drops to 0 fps.
    fn idle(&mut self, shared: &Shared, screen: u8) {
        self.since.get_or_insert_with(Instant::now);
        self.report(shared, screen);
    }

    fn report(&mut self, shared: &Shared, screen: u8) {
        let Some(since) = self.since else { return };
        let elapsed = since.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let n = self.frames.max(1) as f64;
        let fps = self.frames as f64 / elapsed.as_secs_f64();
        let mbps = self.bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6;
        let encode_ms = self.encode.as_secs_f64() * 1e3 / n;
        log::debug!(
            "{fps:.1} fps, {mbps:.1} Mbit/s, per frame: scale {:.1} ms, encode {encode_ms:.1} ms, send {:.1} ms",
            self.scale.as_secs_f64() * 1e3 / n,
            self.send.as_secs_f64() * 1e3 / n,
        );
        // A line every five seconds in the normal log: this is the only way
        // to tell "the encoder stopped producing" apart from "the viewer
        // stopped asking" when someone reports a frozen picture.
        let log_now = self
            .last_log
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
        if log_now {
            log::info!(
                "encode: {fps:.1} fps, {mbps:.1} Mbit/s, {encode_ms:.1} ms per frame ({} frames)",
                self.frames
            );
        }
        shared.update_status(|s| {
            if let Some(v) = s.viewers.iter_mut().find(|v| v.screen == screen) {
                v.fps = fps as f32;
                v.mbps = mbps as f32;
                if self.frames > 0 {
                    v.encode_ms = encode_ms as f32;
                }
            }
        });
        let last_log = if log_now { Some(Instant::now()) } else { self.last_log };
        *self = Stats::default();
        self.last_log = last_log;
    }
}

#[cfg(test)]
mod takeover_tests {
    use super::*;
    use crate::state::Settings;

    #[test]
    fn a_screen_is_taken_over_but_other_screens_keep_their_owner() {
        let shared = Shared::new(Settings::default());
        // Session 7 owns the primary, session 8 owns the secondary.
        shared.force_take_screen(0, 7);
        shared.force_take_screen(1, 8);
        assert_eq!(shared.screen_owner(0), Some(7));
        assert_eq!(shared.screen_owner(1), Some(8));

        // A new client force-takes the primary; the secondary is untouched.
        shared.force_take_screen(0, 9);
        assert_eq!(shared.screen_owner(0), Some(9));
        assert_eq!(shared.screen_owner(1), Some(8));

        // Ending session 9 releases only its own screen.
        shared.release_session_screens(9);
        assert_eq!(shared.screen_owner(0), None);
        assert_eq!(shared.screen_owner(1), Some(8));
    }
}

#[cfg(test)]
mod release_on_exit_tests {
    use super::*;
    use crate::protocol::{MouseEvent, Touch};
    use std::sync::atomic::AtomicUsize;

    /// 只数一数 `release_all` 被调用了几次。
    struct CountingSink(Arc<AtomicUsize>);

    impl backend::InputSink for CountingSink {
        fn touch(&mut self, _touch: Touch) {}
        fn mouse(&mut self, _event: MouseEvent) {}
        fn key(&mut self, _keysym: u32, _pressed: bool) {}
        fn release_all(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 会话结束（任何一条返回路径）都要松开按键，且只松一次。
    #[test]
    fn a_finished_session_lets_go_of_its_keys() {
        let calls = Arc::new(AtomicUsize::new(0));
        let sink: Arc<Mutex<Box<dyn backend::InputSink>>> =
            Arc::new(Mutex::new(Box::new(CountingSink(calls.clone()))));
        {
            let _guard = ReleaseOnExit {
                input: sink.clone(),
                reader_done: Arc::new(AtomicBool::new(true)),
            };
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    /// 读线程还没收尾时，先等一会儿再松——否则补完 up 又被最后一条迟到的
    /// keydown 按住。这里用「不置位、超时退出」验证它不会卡死。
    #[test]
    fn the_wait_for_the_reader_is_bounded() {
        let calls = Arc::new(AtomicUsize::new(0));
        let sink: Arc<Mutex<Box<dyn backend::InputSink>>> =
            Arc::new(Mutex::new(Box::new(CountingSink(calls.clone()))));
        let started = std::time::Instant::now();
        {
            let _guard = ReleaseOnExit {
                input: sink.clone(),
                reader_done: Arc::new(AtomicBool::new(false)),
            };
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
