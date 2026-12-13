//! Discovery and one streaming session against an Extendo host.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use socket2::{Domain, Protocol as S2Protocol, SockAddr, Socket as S2Socket, Type as S2Type};

use crate::decode::VideoDecoder;
use crate::hosts::{AddressKind, HostAddress};
use crate::protocol::{
    self, ClientHello, MouseEvent, ServerHello, AUTH_DENIED, AUTH_OK, AUTH_PENDING, DEFAULT_PORT,
    DISCOVERY_PORT, DISCOVERY_QUERY, DISCOVERY_REPLY, MSG_BYE, MSG_CURSOR, MSG_HOST_ADDRS,
    MSG_RATE, MSG_RESIZE, MSG_VIDEO,
};
use crate::tls_client;

/// Test-only: when set, a background thread floods mouse events like a
/// constantly moving pointer (`--stress`).
pub static STRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Latency ceiling for the TCP video stream, deliberately far below what the
/// OS would pick on its own (see the note in `connect`). Big enough never to
/// limit throughput at 6 Mbit/s, small enough that a stall cannot hide
/// seconds of stale frames in the kernel.
const TCP_RECV_BUFFER: usize = 128 * 1024;

/// A host found by UDP broadcast, or picked from the recent list.
#[derive(Debug, Clone)]
pub struct Host {
    /// 用户敲进去（或发现到）的那串主要地址，同时用作 TLS 的 SNI。
    pub address: String,
    pub port: u16,
    pub name: String,
    /// 按尝试顺序排好的入口（v0.5.6 客户端）：IPv4 / IPv6 / 域名可以同时有。
    pub addresses: Vec<HostAddress>,
}

impl Host {
    pub fn new(address: impl Into<String>, port: u16, name: impl Into<String>) -> Self {
        let address = address.into();
        let port = if port == 0 { DEFAULT_PORT } else { port };
        Self {
            name: name.into(),
            addresses: vec![HostAddress::from_text(&address, port)],
            address,
            port,
        }
    }

    /// 带完整尝试顺序的一台主机（来自「最近连接」）。
    pub fn with_plan(
        address: impl Into<String>,
        port: u16,
        name: impl Into<String>,
        addresses: Vec<HostAddress>,
    ) -> Self {
        let address = address.into();
        Self {
            name: name.into(),
            address,
            port: if port == 0 { DEFAULT_PORT } else { port },
            addresses,
        }
    }

    pub fn label(&self) -> String {
        format!("{}  ({}:{})", self.name, self.address, self.port)
    }
}

/// 字面量地址（IP）一次尝试给多久。和安卓端一致：2.5 秒。
const LITERAL_TIMEOUT: Duration = Duration::from_secs(3);
/// 域名解析出来的每个地址给多久（DNS 本身可能慢，给宽一点）。
const NAME_TIMEOUT: Duration = Duration::from_secs(5);

/// TLS 握手用的服务器名（v0.6.5）。`txt://` 记号已随 TXT 功能移除；
/// 这里只剩清理工作：去空白、去尾点、去 `域名:端口` 里的端口。
/// 主机不看 SNI，证书指纹才是身份。
fn tls_name(address: &str) -> String {
    let rest = address.trim().trim_end_matches('.');
    match rest.rsplit_once(':') {
        Some((d, p)) if !d.is_empty() && !d.contains(':') && p.parse::<u16>().map(|p| p > 0).unwrap_or(false) => {
            d.to_string()
        }
        _ => rest.to_string(),
    }
}

/// 按 [Host::addresses] 的顺序拨号。
///
/// 返回（连接、实际到达的 IP、实际用的端口、这次解析出的全部地址）。端口
/// 单独带回：TXT / 域名入口可以带自己的非常规端口（`11.12.23.56:5556`），
/// 记账时要用它而不是顶层端口（v0.6.0）。第三项用来回填「从没用过的那一
/// 族」：域名答一次 A + AAAA，两族就都有了。
///
/// 顺序由 `HostBook::attempt_order` 决定：上次成功的那条排头，其次 IPv4 →
/// IPv6 → 域名 → TXT。同一个 IP 在表里出现两次（例如域名解析出来的正好是
/// 表里那条 IPv4）只会拨一次。
fn open_tcp(host: &Host) -> Result<(TcpStream, String, u16, Vec<String>)> {
    let port = if host.port == 0 { DEFAULT_PORT } else { host.port };
    let mut plan = host.addresses.clone();
    if plan.is_empty() {
        plan.push(HostAddress::from_text(&host.address, port));
    }
    let mut tried: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut resolved: Vec<String> = Vec::new();
    let mut last: Option<anyhow::Error> = None;

    // 逐个目标拨（域名/TXT 解析出的每个地址算一个目标）。
    macro_rules! try_literal {
        ($ip:expr, $p:expr, $timeout:expr) => {{
            let ip = $ip;
            if tried.insert(ip.clone()) {
                match dial_addr(&ip, $p, $timeout) {
                    Ok(stream) => {
                        log::info!("连上 {ip}:{}", $p);
                        return Ok((stream, ip, $p, resolved));
                    }
                    Err(e) => {
                        log::warn!("{ip}:{} 没响应：{e}", $p);
                        last = Some(e);
                    }
                }
            }
        }};
    }

    for entry in &plan {
        let value = entry.value.trim();
        if value.is_empty() {
            continue;
        }
        let entry_port = if entry.port == 0 { DEFAULT_PORT } else { entry.port };
        if entry.kind == AddressKind::Name {
            let list = match (value, entry_port).to_socket_addrs() {
                Ok(list) => list.collect::<Vec<SocketAddr>>(),
                Err(e) => {
                    log::warn!("域名 {value} 解析失败：{e}");
                    last = Some(e.into());
                    continue;
                }
            };
            for sa in list {
                let ip = sa.ip().to_string();
                if ip.contains('%') {
                    // fe80:: 之类带 scope 的链路本地地址，跨网段没意义。
                    continue;
                }
                if !resolved.contains(&ip) {
                    resolved.push(ip.clone());
                }
                try_literal!(ip, entry_port, NAME_TIMEOUT);
            }
        } else if entry.kind == AddressKind::Txt {
            // txt:// 功能已移除（v0.6.5）：旧记录残留的入口，直接跳过。
            continue;
        } else {
            let ip = value.trim_start_matches('[').trim_end_matches(']').to_string();
            try_literal!(ip, entry_port, LITERAL_TIMEOUT);
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("无法连接 {}:{}", host.address, host.port)))
}

/// One connect attempt to an IP literal. No name resolution happens here even
/// if a name is passed: `to_socket_addrs` on an IP string is purely local.
fn dial_addr(ip: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (ip, port)
        .to_socket_addrs()
        .with_context(|| format!("{ip} 不是有效地址"))?
        .collect();
    let sa = addrs.first().ok_or_else(|| anyhow!("{ip} 不是有效地址"))?;
    Ok(TcpStream::connect_timeout(sa, timeout)?)
}

/// Broadcasts the discovery query on the local networks and collects replies.
pub fn discover(seconds: u64) -> Vec<Host> {
    let socket = match UdpSocket::bind(("0.0.0.0", 0)) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("discovery disabled: cannot bind UDP: {e}");
            return Vec::new();
        }
    };
    let _ = socket.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = socket.set_broadcast(true);
    // The global broadcast plus every /24 this machine belongs to; some
    // routers and AP-isolated networks drop 255.255.255.255.
    let mut targets: Vec<String> = vec!["255.255.255.255".into()];
    for ip in local_ips() {
        if let Some((prefix, _)) = ip.rsplit_once('.') {
            let b = format!("{}.255", prefix);
            if !targets.contains(&b) {
                targets.push(b);
            }
        }
    }
    let mut seen: HashMap<(String, u16), Host> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        for t in &targets {
            let _ = socket.send_to(DISCOVERY_QUERY, (t.as_str(), DISCOVERY_PORT));
        }
        let mut buf = [0u8; 256];
        loop {
            match socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let mut parts = text.split_whitespace();
                    if parts.next() != Some(std::str::from_utf8(DISCOVERY_REPLY).unwrap()) {
                        continue;
                    }
                    let Some(port) = parts.next().and_then(|p| p.parse::<u16>().ok()) else {
                        continue;
                    };
                    let name = parts.collect::<Vec<_>>().join(" ");
                    let address = from.ip().to_string();
                    let name = if name.is_empty() {
                        "Extendo 主机".to_string()
                    } else {
                        name
                    };
                    seen.entry((address.clone(), port)).or_insert_with(|| {
                        Host::with_plan(
                            address.clone(),
                            port,
                            name,
                            vec![HostAddress::from_text(&address, port)],
                        )
                    });
                }
                Err(_) => break,
            }
        }
    }
    seen.into_values().collect()
}

/// Best effort list of this machine's IPv4 addresses (a connected UDP socket
/// picks the route without sending any packet).
fn local_ips() -> Vec<String> {
    let mut out = Vec::new();
    for host in ["8.8.8.8:80", "1.1.1.1:80", "192.168.1.1:80", "10.0.0.1:80"] {
        if let Ok(s) = UdpSocket::bind(("0.0.0.0", 0)) {
            if s.connect(host).is_ok() {
                if let Ok(addr) = s.local_addr() {
                    let ip = addr.ip().to_string();
                    if !ip.starts_with("0.") && !out.contains(&ip) {
                        out.push(ip);
                    }
                }
            }
        }
    }
    out
}

/// Everything the viewer can send while streaming: mouse gestures and
/// keyboard events (as X11 keysyms, matching the Android app's soft keyboard).
#[derive(Debug, Clone, Copy)]
pub enum InputEvent {
    Mouse(MouseEvent),
    Key { keysym: u32, pressed: bool },
}

/// A streaming session that is already past hello, auth and server hello.
#[allow(dead_code)]
pub struct Session {
    pub hello: ServerHello,
    pub frames: Receiver<crate::decode::VideoFrame>,
    input: Sender<InputEvent>,
    writer: tls_client::TlsWriter,
    socket: TcpStream,
    /// UDP socket for mouse input, when the host offers it.
    udp: Option<UdpSocket>,
    /// UDP socket the video arrives on (kept alive until the session ends).
    video_udp: Option<UdpSocket>,
    pub closed: Arc<AtomicBool>,
    /// 主机主动说了再见（`MSG_BYE`，v0.3.37）。`closed` 只说"断了"，
    /// 这个说"是主机那边点了断开"—— 有了它，自动重连才知道该不该停。
    pub host_bye: Arc<AtomicBool>,
    /// 主机因新设备接管而结束会话（v0.6.5）：文案更中性，且同样不重连。
    pub host_taken_over: Arc<AtomicBool>,
    /// 最近一次指针状态（v0.4.5 的独立通道）。GUI 每帧读一次来画箭头，
    /// 不走视频帧，所以箭头不会跟着帧率走。
    pub cursor: Arc<Mutex<Option<crate::protocol::CursorUpdate>>>,
    /// 指针更新计数。GUI 拿它判断「这一帧有没有新指针」，有就立刻重绘，
    /// 不用等下一个 16 ms 的轮询。
    pub cursor_seq: Arc<std::sync::atomic::AtomicU64>,
    /// 主机自报的实际帧率 / 码率（`MSG_RATE`，v0.7.5）。读线程写，GUI 与
    /// 自适应逻辑读：调低帧率时要把主机自己报的码率原样带回去，否则一条
    /// `MSG_TUNE` 会把主机设的上限一起改掉。
    pub host_fps: Arc<AtomicU32>,
    pub host_kbps: Arc<AtomicU32>,
    /// 解出来的帧数 / 真正上屏的帧数。差额就是"解码比显示快"的那部分：
    /// 持续掉帧说明这条链路已经跟不上主机的帧率，读线程据此把帧率降下来。
    pub decoded: Arc<std::sync::atomic::AtomicU64>,
    pub shown: Arc<std::sync::atomic::AtomicU64>,
    /// Where this session is connected (for reconnects and labels).
    pub peer: String,
    pub port: u16,
    pub peer_name: String,
    /// 主机自报的地址表（v0.5.6 客户端）：`(电脑名, [(family, 地址)])`。
    /// 读线程收到就填一次，GUI 取走写进「最近连接」。
    host_addrs: Arc<Mutex<Option<(String, Vec<(u8, String)>)>>>,
}

impl Session {
    /// 取走主机上报的地址表；没有就是 `None`。
    pub fn take_host_addrs(&self) -> Option<(String, Vec<(u8, String)>)> {
        self.host_addrs.lock().ok().and_then(|mut slot| slot.take())
    }
}

impl Session {
    /// 仅供 `--stress` 与无头测试使用；GUI 自 v0.4.0 起不再发送键鼠。
    #[allow(dead_code)]
    pub fn send_mouse(&self, m: MouseEvent) {
        let _ = self.input.send(InputEvent::Mouse(m));
    }

    #[allow(dead_code)]
    pub fn send_key(&self, keysym: u32, pressed: bool) {
        let _ = self.input.send(InputEvent::Key { keysym, pressed });
    }

    #[allow(dead_code)]
    pub fn request_keyframe(&self) {
        let mut w = self.writer.clone();
        let _ = protocol::write_keyframe_request(&mut w);
        let _ = w.flush();
    }

    /// Tears the connection down; the reader thread then reports closed.
    pub fn close(&self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

/// The host accepted the connection (TCP + TLS + hello + auth) but dropped it
/// before the first frame arrived. Usually the host could not start capturing
/// (another mirroring session holds the screen, or the virtual display is not
/// ready), so retrying is worth it.
#[derive(Debug)]
pub struct EarlyDrop {
    pub message: String,
}

impl std::fmt::Display for EarlyDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EarlyDrop {}

fn early_drop(message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(EarlyDrop { message: message.into() })
}

/// Binds the UDP video-receive socket with a generous kernel buffer: a large
/// keyframe arrives as 100+ datagrams in a burst and the 64KB Windows default
/// would silently drop most of them before the receive loop drains in time.
fn bind_video_udp() -> Result<UdpSocket> {
    let s = S2Socket::new(Domain::IPV4, S2Type::DGRAM, Some(S2Protocol::UDP))?;
    if let Err(e) = s.set_recv_buffer_size(1 << 21) {
        log::debug!("can't grow the UDP receive buffer: {e}");
    }
    s.bind(&SockAddr::from(std::net::SocketAddrV4::new(
        std::net::Ipv4Addr::UNSPECIFIED,
        0,
    )))?;
    Ok(s.into())
}

/// Completes just the TLS handshake to learn the host's certificate
/// fingerprint; the host logs a failed handshake, which is harmless.
///
/// 顺带把这次实际到达的 IP 和域名解析出的全部地址交回去，调用方可写进
/// 「最近连接」：前者是「上次成功的那条」，后者补齐从没用过的那一族。
pub fn probe(host: &Host) -> Result<([u8; 32], String, u16, Vec<String>)> {
    let (stream, reached, reached_port, resolved) = open_tcp(host)?;
    let (_, _, fingerprint) = tls_client::connect(stream, &tls_name(&host.address))
        .map_err(|e| anyhow!("加密握手失败: {e}"))?;
    Ok((fingerprint, reached, reached_port, resolved))
}

/// Establishes the session: TLS, hello, auth (waits while the host shows the
/// pairing dialog) and the host's hello.
pub fn connect(host: &Host, name: &str, hello: &ClientHello) -> Result<Session> {
    // 用户这次点名要的帧率（0 = 交给主机定）。读线程用它当自适应节流的上限，
    // 下面 `hello` 会被 server hello 遮蔽，所以先取出来。
    let request_fps = hello.fps as u32;
    // 硬件解码器要在会话开始前就知道画面尺寸（它按这个尺寸定输入类型），
    // 同样得在 `hello` 被遮蔽之前取走。
    let request_size = (hello.width as u32, hello.height as u32);
    let (stream, reached, _reached_port, _resolved) = open_tcp(host)?;
    log::debug!("会话连接建立在 {reached}");
    // v0.3.12: the same latency ceiling the Android viewer uses. Set before
    // the TLS wrap so it lands on the raw socket. Windows grows its receive
    // window on its own whenever this side reads slower than the host sends,
    // and TCP cannot discard what it has already accepted - so one hiccup
    // would otherwise cost its own duration *plus* the whole inflated window.
    // 128 KiB is ~8x this link's bandwidth-delay product and never throttles.
    if let Err(e) = socket2::SockRef::from(&stream).set_recv_buffer_size(TCP_RECV_BUFFER) {
        log::debug!("can't cap the TCP receive buffer: {e}");
    }
    let (reader, writer, _fp) = tls_client::connect(stream, &tls_name(&host.address))
        .map_err(|e| anyhow!("加密握手失败: {e}"))?;
    let mut reader = reader;
    // The host may wait for its user to allow the pairing; don't time out
    // during hello/auth. Cleared once streaming starts.
    reader.set_read_timeout(Some(Duration::from_secs(180)))?;

    // Hello first (the host reads it right after the handshake).
    {
        // 顺带要求主机把它的地址表发过来（v0.5.6 客户端起）：不带这个 flag 的
        // 旧客户端永远收不到那条消息，所以旧主机不会多发东西。
        let mut hello = hello.clone();
        hello.flags |= protocol::FLAG_WANT_ADDRS;
        let mut w = writer.clone();
        protocol::write_client_hello(&mut w, &hello)?;
        w.flush()?;
    }

    // Auth: OK, DENIED, or PENDING (the host is showing its pairing dialog).
    let mut verdict = [0u8; 1];
    read_exact(&mut reader, &mut verdict).map_err(|e| {
        early_drop(format!(
            "主机在授权阶段就断开了连接：可能主机端没有打开 Extendo 窗口来允许这台设备（{e}）"
        ))
    })?;
    if verdict[0] == AUTH_PENDING {
        log::info!("the computer is asking its user; waiting for the decision");
        read_exact(&mut reader, &mut verdict).map_err(|e| {
            early_drop(format!("等待主机确认时连接被断开：请在主机端窗口点「允许」（{e}）"))
        })?;
    }
    match verdict[0] {
        AUTH_OK => {}
        AUTH_DENIED => anyhow::bail!("电脑拒绝了这个设备（未配对或未允许）"),
        other => anyhow::bail!("意外的授权回应 {other}"),
    }

    // The host's hello arrives once the first encoder is up (it streams as
    // soon as the screen changes, so this can take a moment on a static
    // desktop).
    let mut screens: Vec<protocol::ScreenInfo> = Vec::new();
    let hello = protocol::read_server_hello(&mut reader, &mut screens).map_err(|e| {
        early_drop(format!(
            "主机收下了连接，但没能开始发送画面：主机端采集屏幕失败。\
             常见原因是已有另一路画面正在采集（另一台设备还连着、或 WireView/Parsec 在跑），\
             或虚拟显示器没就绪。请看主机端 Extendo 的「活动日志」里 cannot capture 那行（{e}）"
        ))
    })?;
    if hello.deny != protocol::DENY_NONE {
        let why = match hello.deny {
            protocol::DENY_SCREEN_BUSY => {
                "这块屏正在被另一台设备使用。换一块屏，或等对方先断开。"
            }
            protocol::DENY_NO_SUCH_SCREEN => {
                "主机没有这块屏。主机只接了一块显示器时，请选「主屏」。"
            }
            protocol::DENY_HOST_BUSY => {
                "这台电脑正在被另一台设备使用（Extendo 一次只接一路）。等对方断开再连。"
            }
            _ => "主机拒绝了这次连接。",
        };
        return Err(early_drop(why.to_string()));
    }
    if hello.codec != protocol::CODEC_H264 {
        anyhow::bail!("主机使用了未知的视频编码 {}", hello.codec);
    }
    log::info!(
        "正在接收 {}x{}（协议 v{}，屏 {}{}）",
        hello.width,
        hello.height,
        hello.version,
        if hello.assigned == 0xFF {
            "虚拟".to_string()
        } else {
            hello.assigned.to_string()
        },
        screens
            .get(hello.assigned as usize)
            .filter(|s| s.primary)
            .map(|_| " 主屏")
            .unwrap_or("")
    );

    // No timeout once streaming: a static desktop can be silent for hours.
    reader.set_read_timeout(None)?;

    // Get the underlying socket for shutdown support.
    let socket = reader.socket_clone()?;
    let closed = Arc::new(AtomicBool::new(false));
    let host_bye = Arc::new(AtomicBool::new(false));
    let host_taken_over = Arc::new(AtomicBool::new(false));

    // Video over UDP with per-frame FEC (see the host's video_udp.rs): bind
    // an ephemeral port and report it over TCP; encoded frames then arrive
    // as unretransmitted datagrams instead of a TCP stream.
    let mut video_udp = None;
    // v0.3.11: no receive socket at all unless UDP video is switched on - the
    // host serves TCP now, and a probe from here would only ask for a stream
    // that is never going to be sent.
    if protocol::VIDEO_OVER_UDP && hello.udp_port != 0 {
        match bind_video_udp() {
            Ok(s) => {
                let port = s.local_addr().map(|a| a.port()).unwrap_or(0);
                // Probe from the video socket itself: it punches a NAT hole
                // and lets the host learn the real return address instead
                // of trusting the TCP peer IP (wrong behind NAT).
                let probed = (|| -> Result<()> {
                    let host_ip = socket.peer_addr()?.ip();
                    let dst = std::net::SocketAddr::new(normalize_ip(host_ip), hello.udp_port);
                    s.send_to(
                        &[0x56u8, b'E', b'X', b'T', b'0', b'1', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                        dst,
                    )?;
                    Ok(())
                })();
                if let Err(e) = probed {
                    log::debug!("UDP video probe failed: {e}");
                }
                let mut w = writer.clone();
                let told = protocol::write_udp_video(&mut w, port).and_then(|_| w.flush());
                if port != 0 && told.is_ok() {
                    log::info!("画面走 UDP + FEC（本机端口 {port}，丢包不重传）");
                    video_udp = Some(s);
                } else {
                    log::info!("UDP video unavailable; video stays on TCP");
                }
            }
            Err(e) => log::info!("UDP video unavailable ({e}); video stays on TCP"),
        }
    }

    // One decoder shared by whichever path delivers frames (UDP or TCP).
    // 硬件解码器在第一次解码时才真正打开（见 `decode.rs`）：它得开在解码
    // 线程上，Media Foundation 的对象不跨线程使用。
    let decoder = match VideoDecoder::new(
        request_size.0,
        request_size.1,
        if request_fps == 0 { 30 } else { request_fps },
    ) {
        Ok(d) => Arc::new(std::sync::Mutex::new(d)),
        Err(e) => {
            log::error!("解码器初始化失败: {e:#}");
            closed.store(true, Ordering::Relaxed);
            return Err(anyhow!("解码器初始化失败: {e:#}"));
        }
    };

    // Mouse input over UDP when the host offers it (keys stay on TLS/TCP for
    // reliability). A connected UDP socket picks the same route as the TCP
    // stream, and datagrams replace each other instead of queueing latency.
    let udp = if hello.udp_port != 0 {
        let peer_ip = socket.peer_addr().map(|a| a.ip()).ok();
        if let Some(ip) = peer_ip {
            match UdpSocket::bind("0.0.0.0:0") {
                Ok(s) => match s.connect((ip, hello.udp_port)) {
                    Ok(()) => {
                        log::info!("鼠标输入走 UDP {ip}:{}", hello.udp_port);
                        Some(s)
                    }
                    Err(e) => {
                        log::info!("UDP mouse unavailable ({e}); mouse stays on TCP");
                        None
                    }
                },
                Err(e) => {
                    log::info!("UDP mouse unavailable ({e}); mouse stays on TCP");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let (frame_tx, frame_rx) = channel();
    let (input_tx, input_rx) = channel::<InputEvent>();

    // 指针独立通道（v0.4.5）：一个槽 + 一个计数器，读线程写、GUI 读。
    let cursor = Arc::new(Mutex::new(None));
    let cursor_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    // 主机上报的地址表（v0.5.6 客户端）：读线程填一次，GUI 取走。
    let host_addrs: Arc<Mutex<Option<(String, Vec<(u8, String)>)>>> = Arc::new(Mutex::new(None));
    // 主机实际跑的帧率/码率，加上解码与上屏的计数（v0.7.5）。三者都由读
    // 线程用来判断"这条链路还跟不跟得上"。
    let host_fps = Arc::new(AtomicU32::new(0));
    let host_kbps = Arc::new(AtomicU32::new(0));
    let decoded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let shown = Arc::new(std::sync::atomic::AtomicU64::new(0));

    // TCP video frames are skipped only once UDP video is actually
    // flowing; until the first datagram arrives the TCP stream is the
    // fallback (e.g. if the host never learned our port).
    let udp_video_alive = Arc::new(AtomicBool::new(false));
    {
        let reader = reader;
        let closed = closed.clone();
        let bye = host_bye.clone();
        let taken_over = host_taken_over.clone();
        let decoder = decoder.clone();
        let frame_tx = frame_tx.clone();
        let alive = udp_video_alive.clone();
        let cursor = cursor.clone();
        let cursor_seq = cursor_seq.clone();
        let addrs_slot = host_addrs.clone();
        // 读线程要能主动说两件事：解不动了要关键帧（v0.7.5 起不再等主机
        // 两秒的 GOP），跟不上就把帧率降下来。两个都走同一条 TLS 写通道，
        // `TlsWriter` 自己带锁，和输入线程互不踩。
        let mut control = writer.clone();
        // hello 里用户要的帧率（0 = 让主机定），自适应时的上限。
        let hello_fps = request_fps;
        let (r_fps, r_kbps) = (host_fps.clone(), host_kbps.clone());
        let (r_dec, r_shown) = (decoded.clone(), shown.clone());
        thread::Builder::new().name("viewer-read".into()).spawn(move || {
            // 这条线程承担解码，是最怕被别的进程挤掉的一环（v0.7.6）。
            crate::raise_thread_priority("viewer-read");
            read_loop(
                reader,
                decoder,
                frame_tx,
                closed,
                bye,
                taken_over,
                alive,
                cursor,
                cursor_seq,
                addrs_slot,
                &mut control,
                r_fps,
                r_kbps,
                r_dec,
                r_shown,
                hello_fps,
            );
        })?;
    }
    if let Some(sock) = video_udp.as_ref() {
        let sock = sock.try_clone()?;
        let expected_ip = socket
            .peer_addr()
            .map(|a| normalize_ip(a.ip()))
            .ok();
        let decoder = decoder.clone();
        let frame_tx = frame_tx.clone();
        let mut writer = writer.clone();
        let closed = closed.clone();
        let alive = udp_video_alive.clone();
        let _ = sock.set_read_timeout(Some(Duration::from_millis(300)));
        thread::Builder::new().name("video-udp".into()).spawn(move || {
            let mut assembler = VideoAssembler::new();
            let mut buf = [0u8; 2048];
            // The host sends a heartbeat datagram every 500ms while UDP
            // video is on. If they stop arriving, the link is dead (or was
            // never alive) and TCP video must take over again.
            let mut last_packet = Instant::now();
            let mut gave_up = false;
            let mut last_dec_fail: Option<Instant> = None;
            // Losses beyond parity keep the client asking for keyframes while
            // heartbeats still arrive, so the silence watchdog above can't
            // see the problem. If the client keeps asking and completes no
            // frames at all for 5s, UDP is unusable: fall back to TCP.
            let mut win_start = Instant::now();
            let mut win_requests = 0u32;
            let mut win_frames = 0u32;
            // One keyframe request per 300ms no matter which path asks: an
            // unthrottled flood forces a new IDR per frame, and huge IDRs
            // are exactly what burst-loses packets on WiFi.
            let mut last_req: Option<Instant> = None;
            let mut throttle_req = |writer: &mut tls_client::TlsWriter,
                                    win_requests: &mut u32| {
                let now = Instant::now();
                if last_req
                    .map(|t| now.duration_since(t) >= Duration::from_millis(300))
                    .unwrap_or(true)
                {
                    last_req = Some(now);
                    *win_requests += 1;
                    send_keyframe_request(writer);
                }
            };
            loop {
                if closed.load(Ordering::Relaxed) {
                    break;
                }
                if !gave_up && last_packet.elapsed() > Duration::from_secs(3) {
                    log::info!("no UDP video for 3s; asking the host for TCP video");
                    let _ = protocol::write_udp_video_off(&mut writer);
                    let _ = writer.flush();
                    alive.store(false, Ordering::Relaxed);
                    gave_up = true;
                    break;
                }
                match sock.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        if expected_ip != Some(normalize_ip(from.ip())) {
                            continue;
                        }
                        last_packet = Instant::now();
                        let feed = assembler.feed(&buf[..n]);
                        if feed.keyframe {
                            throttle_req(&mut writer, &mut win_requests);
                        }
                        if let Some(data) = feed.frame {
                            win_frames += 1;
                            // Switching from the TCP fallback to UDP only at
                            // a frame boundary keeps the H.264 bitstream in
                            // order (packets alone can reorder the handoff).
                            alive.store(true, Ordering::Relaxed);
                            if deliver_frame(&decoder, &data, &frame_tx, &mut (0, 0))
                                == Deliver::DecodeFail
                            {
                                // References were lost (e.g. the transport
                                // handoff): a fresh keyframe restarts the
                                // decode, throttled like every other request.
                                let now = Instant::now();
                                if last_dec_fail
                                    .map(|t| now.duration_since(t) >= Duration::from_millis(300))
                                    .unwrap_or(true)
                                {
                                    last_dec_fail = Some(now);
                                    throttle_req(&mut writer, &mut win_requests);
                                }
                            }
                        }
                        if win_start.elapsed() >= Duration::from_secs(5) {
                            if win_requests >= 10 && win_frames == 0 {
                                log::warn!(
                                    "UDP video keeps losing whole frames ({} keyframe requests, 0 decoded in 5s); falling back to TCP",
                                    win_requests
                                );
                                let _ = protocol::write_udp_video_off(&mut writer);
                                let _ = writer.flush();
                                alive.store(false, Ordering::Relaxed);
                                gave_up = true;
                                break;
                            }
                            win_start = Instant::now();
                            win_requests = 0;
                            win_frames = 0;
                        }
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        // A lost frame may leave the stream frozen on a
                        // static screen until the next change: ask now.
                        if assembler.keyframe_needed() {
                            throttle_req(&mut writer, &mut win_requests);
                        }
                    }
                    Err(_) => break,
                }
            }
        })?;
    }
    {
        let mut writer = writer.clone();
        let closed = closed.clone();
        // The Session keeps the original; the writer thread gets a clone.
        let udp_thread = udp
            .as_ref()
            .map(|u| u.try_clone())
            .transpose()
            .unwrap_or(None);
        thread::Builder::new().name("viewer-write".into()).spawn(move || {
            while let Ok(ev) = input_rx.recv() {
                let ok = match ev {
                    InputEvent::Mouse(m) => send_mouse(&mut writer, udp_thread.as_ref(), m),
                    InputEvent::Key { keysym, pressed } => {
                        protocol::write_key(&mut writer, keysym, pressed)
                    }
                };
                if closed.load(Ordering::Relaxed) || ok.is_err() {
                    break;
                }
                let _ = writer.flush();
            }
        })?;
    }

    if STRESS.load(Ordering::Relaxed) {
        let writer = writer.clone();
        thread::Builder::new().name("viewer-stress".into()).spawn(move || {
            // Keep writing for a while even after the read side dies: mimics
            // the GUI still sending pointer moves before it notices.
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut t = 0.0f32;
            let mut sent = 0u64;
            while Instant::now() < deadline {
                t += 0.05;
                let m = MouseEvent::MoveTo {
                    x: 0.5 + 0.4 * t.sin(),
                    y: 0.5 + 0.4 * (t * 1.7).cos(),
                };
                let mut w = writer.clone();
                if protocol::write_mouse(&mut w, m).is_err() {
                    log::info!("stress writer: write failed after {sent} messages");
                    break;
                }
                // 每 10 轮补一对按键（v0.6.1）：验证 write_key 与主机端
                // read_client_message 的按键解析，不用真去敲键盘。
                if sent % 10 == 0 {
                    let keysym = 0x61 + ((sent / 10) % 26) as u32; // a..z
                    let _ = protocol::write_key(&mut w, keysym, true);
                    let _ = protocol::write_key(&mut w, keysym, false);
                }
                let _ = w.flush();
                sent += 1;
                thread::sleep(Duration::from_millis(16));
            }
            log::info!("stress writer ended after {sent} messages");
        })?;
    }

    Ok(Session {
        hello,
        frames: frame_rx,
        input: input_tx,
        writer,
        socket,
        udp,
        video_udp,
        closed,
        host_bye,
        host_taken_over,
        cursor,
        cursor_seq,
        host_addrs,
        host_fps,
        host_kbps,
        decoded,
        shown,
        peer: host.address.clone(),
        port: host.port,
        peer_name: name.to_string(),
    })
}

/// Mouse goes over UDP when available (datagrams can't queue up behind video
/// frames); falls back to the TCP stream on any send error.
fn send_mouse(
    writer: &mut tls_client::TlsWriter,
    udp: Option<&UdpSocket>,
    m: MouseEvent,
) -> std::io::Result<()> {
    if let Some(udp) = udp {
        let mut buf = Vec::with_capacity(64);
        if protocol::write_mouse(&mut buf, m).is_ok() {
            if udp.send(&buf).is_ok() {
                return Ok(());
            }
        }
    }
    protocol::write_mouse(writer, m)
}

fn read_exact(r: &mut impl std::io::Read, buf: &mut [u8]) -> Result<()> {
    std::io::Read::read_exact(r, buf).context("连接已断开")
}

/// IPv4-mapped IPv6 (dual-stack sockets) compares equal to plain IPv4.
fn normalize_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        other => other,
    }
}

fn send_keyframe_request(writer: &tls_client::TlsWriter) {
    let mut w = writer.clone();
    if protocol::write_keyframe_request(&mut w).is_ok() {
        let _ = w.flush();
    }
}

/// 自适应节流的底线：再慢也不再往下压。
///
/// 20 fps 是一块副屏还能用的下限——低于它，拖动窗口和看光标都已经不像
/// "实时"了，用户宁可看到轻微的滞后也不想看幻灯片。
const MIN_TUNE_FPS: u32 = 20;

/// 告诉主机改帧率，码率原样递回主机自己报过的值（不猜）。
fn send_tune(writer: &mut tls_client::TlsWriter, fps: u16, kbps: u32) {
    if protocol::write_tune(writer, fps, kbps).is_ok() {
        let _ = writer.flush();
    }
}

/// Decodes one access unit and hands the frame to the GUI; returns false
/// when the frame channel closed.
/// Result of handing one encoded frame to the decoder.
#[derive(PartialEq)]
enum Deliver {
    /// A picture came out and went to the GUI.
    Frame,
    /// Decoded, but nothing to show yet (a non-displayable unit, a parameter
    /// set, the first frames of a stream).
    Ok,
    /// The decoder rejected the frame (references lost etc.) — the caller
    /// should ask the host for a keyframe.
    DecodeFail,
    /// The frame sink is gone; the session is ending.
    Closed,
}

fn deliver_frame(
    decoder: &Arc<std::sync::Mutex<VideoDecoder>>,
    data: &[u8],
    frame_tx: &Sender<crate::decode::VideoFrame>,
    size: &mut (usize, usize),
) -> Deliver {
    let mut dec = decoder.lock().unwrap();
    match dec.decode(data) {
        Ok(Some(frame)) => {
            *size = (frame.width, frame.height);
            if frame_tx.send(frame).is_ok() {
                Deliver::Frame
            } else {
                Deliver::Closed
            }
        }
        Ok(None) => Deliver::Ok,
        Err(e) => {
            log::warn!("解码跳过一帧: {e:#}");
            Deliver::DecodeFail
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_loop(
    mut reader: tls_client::TlsReader,
    decoder: Arc<std::sync::Mutex<VideoDecoder>>,
    frame_tx: Sender<crate::decode::VideoFrame>,
    closed: Arc<AtomicBool>,
    host_bye: Arc<AtomicBool>,
    host_taken_over: Arc<AtomicBool>,
    udp_video_alive: Arc<AtomicBool>,
    cursor: Arc<Mutex<Option<crate::protocol::CursorUpdate>>>,
    cursor_seq: Arc<std::sync::atomic::AtomicU64>,
    host_addrs: Arc<Mutex<Option<(String, Vec<(u8, String)>)>>>,
    control: &mut tls_client::TlsWriter,
    host_fps: Arc<AtomicU32>,
    host_kbps: Arc<AtomicU32>,
    decoded: Arc<std::sync::atomic::AtomicU64>,
    shown: Arc<std::sync::atomic::AtomicU64>,
    hello_fps: u32,
) {
    let mut frames = 0u64;
    let mut bytes = 0u64;
    let mut last_size = (0usize, 0usize);
    let mut seen_kinds: Vec<u8> = Vec::new();
    // 解码耗时 EWMA（毫秒）与自适应节流的账（v0.7.5）。
    let mut decode_ms = 0.0f64;
    let mut lowered_from = 0u32;
    // 连着几个两秒窗口"跟不上"：一次抖动（垂直同步相位、窗口刚恢复）不降帧率。
    let mut behind_windows = 0u32;
    let mut last_tune: Option<Instant> = None;
    let mut last_kf_request: Option<Instant> = None;
    // 帧率上限：用户在 hello 里点名就用它，否则学主机自己报过的最高值。
    let mut ceiling_fps = hello_fps;
    let mut next_review = Instant::now() + Duration::from_secs(2);
    // 上一轮统计的基准，用来算这一窗口里"解出来多少、上屏多少"。
    let mut prev_decoded = 0u64;
    let mut prev_shown = 0u64;
    loop {
        // 每两秒看一次这条链路还跟不跟得上（v0.7.5）。
        //
        // 以前这里什么都不做：软件解 2560×1600 的 H.264 跟不上时，读线程
        // 变慢，TCP 收到的字节堆在内核和发送缓冲里，画面一帧帧往后排——表现
        // 不是"掉帧"，而是"鼠标动完半秒画面才动"。主机那侧其实早就支持
        // `MSG_TUNE` 动态改帧率，只是这个客户端从来没发过。
        if Instant::now() >= next_review {
            next_review = Instant::now() + Duration::from_secs(2);
            let fps = host_fps.load(Ordering::Relaxed);
            let kbps = host_kbps.load(Ordering::Relaxed);
            let dec = decoded.load(Ordering::Relaxed);
            let shw = shown.load(Ordering::Relaxed);
            let (d_dec, d_shw) = (dec - prev_decoded, shw - prev_shown);
            prev_decoded = dec;
            prev_shown = shw;
            if fps > 0 && kbps > 0 && frames > 0 {
                let interval = 1000.0 / fps as f64;
                // 两条"跟不上"的证据：解码本身就吃掉将近一整帧的时间，或者
                // 解出来的帧有一截根本没上屏（GUI 也在拖后腿）。两者都只会
                // 让队列越积越长。
                //
                // 窗口最小化时 GUI 一帧都不画，那是"没人看"而不是"跟不上"：
                // 这一窗口一帧都没上屏就只信解码耗时，免得缩到托盘里回来发现
                // 帧率被压到 20。
                //
                // 上屏这一条要看得粗一些（v0.8.9）：60 fps 的流放在 60 Hz 屏上，
                // 解码完成时刻和垂直同步的相位本来就对不齐，两秒里被合并掉三四帧
                // 是常态。以前写的是"少 5 帧就降"，于是 60 → 55 → 50 一路滑到
                // 20，而且恢复条件（解码耗时 < 半帧）对"硬解+回读"这条路太严，
                // 掉下去基本回不来 —— 电脑端"越看越卡"就是这么来的。现在只有
                // 丢掉两成以上（GUI 明显画不动）才算证据。
                let painted = d_shw > 0;
                let lost = d_dec.saturating_sub(d_shw) as f64;
                let gui_behind = painted && lost > d_dec as f64 * 0.2 + 4.0;
                let behind = decode_ms > interval * 0.9 || gui_behind;
                if behind {
                    behind_windows += 1;
                } else {
                    behind_windows = 0;
                }
                let cooled = last_tune.is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
                // 连着两个窗口都跟不上才动手，一次抖动不值得降帧率。
                if behind_windows >= 2 && fps > MIN_TUNE_FPS && cooled {
                    let want = (fps - 5).max(MIN_TUNE_FPS);
                    if lowered_from == 0 {
                        lowered_from = fps;
                    }
                    behind_windows = 0;
                    last_tune = Some(Instant::now());
                    send_tune(control, want as u16, kbps);
                    log::info!(
                        "解码跟不上（{decode_ms:.1} ms/帧，主机 {fps} fps，本窗口掉 {} 帧），请主机降到 {want} fps",
                        d_dec.saturating_sub(d_shw)
                    );
                } else if lowered_from > 0 && !behind && decode_ms < interval * 0.6 && fps < lowered_from && cooled {
                    // 只把先前拿走的还回去，绝不越过用户/主机定下的帧率。
                    let want = (fps + 5).min(lowered_from).min(ceiling_fps.max(fps));
                    last_tune = Some(Instant::now());
                    send_tune(control, want as u16, kbps);
                    if want >= lowered_from {
                        lowered_from = 0;
                    }
                    log::info!("解码已经跟得上（{decode_ms:.1} ms/帧），请主机回到 {want} fps");
                }
            }
        }
        match protocol::read_message(&mut reader) {
            Ok(msg) => {
                if !seen_kinds.contains(&msg.kind) {
                    seen_kinds.push(msg.kind);
                    log::info!("收到消息类型 {}（{} 字节）", msg.kind, msg.payload.len());
                }
                match msg.kind {
                // Until the first UDP datagram arrives the TCP stream is the
                // video fallback; afterwards UDP takes over exclusively.
                MSG_VIDEO if !udp_video_alive.load(Ordering::Relaxed) => {
                    if msg.payload.len() > 8 {
                        let nal = &msg.payload[8..];
                        bytes += msg.payload.len() as u64;
                        let t0 = Instant::now();
                        let outcome = deliver_frame(&decoder, nal, &frame_tx, &mut last_size);
                        let ms = t0.elapsed().as_secs_f64() * 1e3;
                        decode_ms = if decode_ms == 0.0 { ms } else { decode_ms * 0.8 + ms * 0.2 };
                        match outcome {
                            Deliver::Closed => break,
                            Deliver::Frame => {
                                frames += 1;
                                decoded.fetch_add(1, Ordering::Relaxed);
                            }
                            Deliver::Ok => {}
                            // 解不动的帧不会自己好起来：主机的 GOP 是两秒，
                            // 干等就是最长两秒的定格画面（v0.7.5）。
                            Deliver::DecodeFail => {
                                let due = last_kf_request
                                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(400));
                                if due {
                                    last_kf_request = Some(Instant::now());
                                    send_keyframe_request(control);
                                }
                            }
                        }
                    }
                }
                MSG_RATE => {
                    if let Some((fps, kbps)) = protocol::read_rate(&msg.payload) {
                        host_fps.store(fps as u32, Ordering::Relaxed);
                        host_kbps.store(kbps, Ordering::Relaxed);
                        if hello_fps == 0 {
                            ceiling_fps = ceiling_fps.max(fps as u32);
                        }
                    }
                }
                // 指针走独立通道（v0.4.5）：不再等下一帧视频，收到就更新槽位，
                // 计数器 +1 让 GUI 立刻重绘。窗口尺寸变化仍然忽略 —— 那需要
                // 重建纹理，走的是另一条路径。
                MSG_CURSOR => {
                    if let Some(c) = protocol::read_cursor(&msg.payload) {
                        if let Ok(mut slot) = cursor.lock() {
                            *slot = Some(c);
                        }
                        cursor_seq.fetch_add(1, Ordering::Relaxed);
                    }
                }
                MSG_RESIZE => {}
                // 主机自报的地址表（v0.5.6 客户端）：紧接着 server hello 来一条，
                // GUI 取走后写进「最近连接」，补齐从没用过的那一族。
                MSG_HOST_ADDRS => {
                    if let Some((name, list)) = protocol::read_host_addrs(&msg.payload) {
                        log::info!(
                            "主机自报电脑名「{name}」，{} 个地址：{}",
                            list.len(),
                            list.iter().map(|(_, a)| a.as_str()).collect::<Vec<_>>().join(", ")
                        );
                        if let Ok(mut slot) = host_addrs.lock() {
                            *slot = Some((name, list));
                        }
                    }
                }
                // 主机点了「断开连接」（v0.3.37）。记下来再退出读循环：
                // GUI 看到这个标志就不自动重连，否则用户刚被踢下线，
                // 一秒后又被自己拉回去。
                MSG_BYE => {
                    let reason = msg.payload.first().copied();
                    log::info!("主机结束会话（MSG_BYE，原因码 {reason:?}）");
                    if reason == Some(protocol::BYE_TAKEN_OVER) {
                        host_taken_over.store(true, Ordering::Relaxed);
                    }
                    host_bye.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
                }
            }
            Err(e) => {
                // 区分"主机正常收尾"和"链路自己断了"：前者读到的是 EOF
                // （UnexpectedEof / 0 字节），后者是连接重置、超时或 TLS
                // 解密失败。用户报"连上没多久就断"时，这两行差别最大的
                // 就是这个（v0.3.36）。
                let why = match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => "主机关闭了连接（EOF）",
                    std::io::ErrorKind::ConnectionReset => "连接被对端重置（RST）",
                    std::io::ErrorKind::ConnectionAborted => "连接被中断",
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                        "读超时：主机不再发送数据"
                    }
                    _ => "连接出错",
                };
                log::info!(
                    "视频流结束：{why} — {e}（共收到 {frames} 帧 / {} KB，最后画面 {}x{}）",
                    bytes / 1024,
                    last_size.0,
                    last_size.1
                );
                break;
            }
        }
    }
    closed.store(true, Ordering::Relaxed);
}

/// Must match the host's `video_udp::PAYLOAD_MAX`.
const PAYLOAD_MAX: usize = 1400;
const PACKET_HEADER: usize = 16;

/// What one UDP video packet produced.
#[derive(Default)]
struct Feed {
    /// A complete access unit, when the frame (or parity recovery) finished.
    frame: Option<Vec<u8>>,
    /// The previous frame was lost beyond repair: ask the host for a keyframe.
    keyframe: bool,
}

/// Reassembles UDP video packets with per-frame XOR parity. One lost packet
/// per frame is reconstructed; worse losses drop the frame and the caller
/// asks the host for a keyframe over TCP.
struct VideoAssembler {
    frame_id: u32,
    frag_count: usize,
    total_len: usize,
    parts: Vec<Option<Vec<u8>>>,
    parity: Option<Vec<u8>>,
    missing: usize,
    assembled: bool,
    /// At least one frame completed: false until then, so any frame advance
    /// also asks for a keyframe (the decoder can't start mid-GOP).
    saw_frame: bool,
    keyframe_requested: Option<Instant>,
}

impl VideoAssembler {
    fn new() -> Self {
        Self {
            frame_id: 0,
            frag_count: 0,
            total_len: 0,
            parts: Vec::new(),
            parity: None,
            missing: 0,
            assembled: false,
            saw_frame: false,
            keyframe_requested: None,
        }
    }

    fn reset(&mut self, id: u32, count: usize, total: usize) {
        self.frame_id = id;
        self.frag_count = count;
        self.total_len = total;
        self.parts = vec![None; count];
        self.parity = None;
        self.missing = count;
        self.assembled = false;
    }

    /// True (throttled to one request per 300 ms) while a frame is missing
    /// packets that parity can't fix and the stream may be frozen.
    fn keyframe_needed(&mut self) -> bool {
        // Incomplete beyond parity's reach, or nothing has ever decoded
        // (e.g. the very first frame was lost on a static screen).
        let pending = (self.frag_count != 0
            && !self.assembled
            && self.missing > 1)
            || !self.saw_frame;
        if !pending {
            return false;
        }
        let now = Instant::now();
        if self
            .keyframe_requested
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(300))
        {
            self.keyframe_requested = Some(now);
            return true;
        }
        false
    }

    fn feed(&mut self, pkt: &[u8]) -> Feed {
        let mut feed = Feed::default();
        if pkt.len() < PACKET_HEADER || pkt[0] != 0x56 {
            return feed;
        }
        let id = u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]);
        let total = u32::from_be_bytes([pkt[5], pkt[6], pkt[7], pkt[8]]) as usize;
        let count = u16::from_be_bytes([pkt[9], pkt[10]]) as usize;
        let idx = u16::from_be_bytes([pkt[11], pkt[12]]) as usize;
        let kind = pkt[13];
        let plen = u16::from_be_bytes([pkt[14], pkt[15]]) as usize;
        if plen != pkt.len() - PACKET_HEADER || count == 0 || count > 2048 {
            return feed;
        }
        if id != self.frame_id {
            // Moving on with packets still missing: that frame is gone, ask
            // the host for a keyframe over the reliable stream.
            let incomplete = self.frag_count != 0 && !self.assembled && self.missing > 0;
            if incomplete {
                self.keyframe_requested = Some(Instant::now());
                feed.keyframe = true;
            }
            self.reset(id, count, total);
        }
        let payload = pkt[PACKET_HEADER..].to_vec();
        if kind == 1 {
            self.parity = Some(payload);
        } else if idx < self.frag_count && self.parts[idx].is_none() {
            self.parts[idx] = Some(payload);
            self.missing -= 1;
        }
        if !self.assembled {
            if let Some(frame) = self.assemble() {
                self.assembled = true;
                self.saw_frame = true;
                feed.frame = Some(frame);
            }
        }
        feed
    }

    /// Completes the frame, reconstructing one missing packet from parity.
    fn assemble(&mut self) -> Option<Vec<u8>> {
        if self.missing == 1 {
            let parity = self.parity.clone()?;
            let m = self.parts.iter().position(|p| p.is_none())?;
            let mut rec = parity;
            for p in self.parts.iter().flatten() {
                for (b, s) in rec.iter_mut().zip(p.iter()) {
                    *b ^= s;
                }
            }
            let len = if m == self.frag_count - 1 {
                self.total_len - (self.frag_count - 1) * PAYLOAD_MAX
            } else {
                PAYLOAD_MAX
            };
            if len > rec.len() {
                return None;
            }
            self.parts[m] = Some(rec[..len].to_vec());
            self.missing = 0;
        }
        if self.missing != 0 {
            return None;
        }
        let mut out = Vec::with_capacity(self.total_len);
        for p in self.parts.iter().flatten() {
            out.extend_from_slice(p);
        }
        if out.len() != self.total_len {
            return None;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // —— TLS 服务器名（v0.6.1）：txt:// 记号不能原样喂给 rustls ——

    #[test]
    fn tls_name_strips_trailing_dot_and_port() {
        assert_eq!(tls_name("ok.smile666.top."), "ok.smile666.top");
        assert_eq!(tls_name("pc.example.com:5556"), "pc.example.com");
        // 坏端口不当端口，整段当域名。
        assert_eq!(tls_name("pc.example.com:abc"), "pc.example.com:abc");
    }

    #[test]
    fn tls_name_keeps_plain_addresses() {
        assert_eq!(tls_name("pc.example.com"), "pc.example.com");
        assert_eq!(tls_name("192.168.1.5"), "192.168.1.5");
        assert_eq!(tls_name("  pc.example.com  "), "pc.example.com");
        assert_eq!(tls_name("2001:db8::61"), "2001:db8::61");
    }

    /// Builds packets exactly like the host's `video_udp::packetize`.
    fn packetize(frame_id: u32, data: &[u8]) -> Vec<Vec<u8>> {
        let n = data.len().div_ceil(PAYLOAD_MAX).max(1);
        let mut packets = Vec::new();
        for i in 0..n {
            let start = i * PAYLOAD_MAX;
            let end = (start + PAYLOAD_MAX).min(data.len());
            let payload = &data[start..end];
            let mut p = Vec::new();
            p.push(0x56u8);
            p.extend_from_slice(&frame_id.to_be_bytes());
            p.extend_from_slice(&(data.len() as u32).to_be_bytes());
            p.extend_from_slice(&(n as u16).to_be_bytes());
            p.extend_from_slice(&(i as u16).to_be_bytes());
            p.push(0u8);
            p.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            p.extend_from_slice(payload);
            packets.push(p);
        }
        let max = packets.iter().map(|p| p.len() - PACKET_HEADER).max().unwrap();
        let mut parity = vec![0u8; max];
        for p in &packets {
            for (b, s) in parity.iter_mut().zip(&p[PACKET_HEADER..]) {
                *b ^= s;
            }
        }
        let mut p = Vec::new();
        p.push(0x56u8);
        p.extend_from_slice(&frame_id.to_be_bytes());
        p.extend_from_slice(&(data.len() as u32).to_be_bytes());
        p.extend_from_slice(&(n as u16).to_be_bytes());
        p.extend_from_slice(&(n as u16).to_be_bytes());
        p.push(1u8);
        p.extend_from_slice(&(parity.len() as u16).to_be_bytes());
        p.extend_from_slice(&parity);
        packets.push(p);
        packets
    }

    fn feed_all(a: &mut VideoAssembler, packets: &[Vec<u8>]) -> Feed {
        let mut out = Feed::default();
        for p in packets {
            let f = a.feed(p);
            if f.frame.is_some() {
                out.frame = f.frame;
            }
            out.keyframe |= f.keyframe;
        }
        out
    }

    #[test]
    fn reassembles_and_recovers_one_loss() {
        for size in [1usize, 300, PAYLOAD_MAX, PAYLOAD_MAX + 1, 50_000] {
            let data: Vec<u8> = (0..size as u32).map(|i| (i % 251) as u8).collect();
            let packets = packetize(7, &data);
            let mut a = VideoAssembler::new();
            let feed = feed_all(&mut a, &packets);
            assert!(feed.frame.as_deref() == Some(&data[..]), "lossless {size}");
            assert!(!feed.keyframe);

            // One data packet lost mid-frame: parity rescues it.
            let n = packets.len() - 1;
            let mut received: Vec<Vec<u8>> = packets
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != n / 2)
                .map(|(_, p)| p.clone())
                .collect();
            let mut a = VideoAssembler::new();
            let feed = feed_all(&mut a, &received);
            assert!(feed.frame.as_deref() == Some(&data[..]), "recovered {size}");

            // Two packets lost: frame dropped, and the next frame's first
            // packet reports the loss as a keyframe request.
            let received: Vec<Vec<u8>> = packets
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != n / 2 && *i != n)
                .map(|(_, p)| p.clone())
                .collect();
            let mut a = VideoAssembler::new();
            let feed = feed_all(&mut a, &received);
            assert!(feed.frame.is_none(), "unrecoverable {size}");
            if n == 1 {
                // Every packet of the frame was lost, so the assembler never
                // saw it at all; the idle-timeout path is what asks for a
                // keyframe here (before any later frame completes).
                assert!(a.keyframe_needed(), "idle timeout asks for keyframe {size}");
            }
            let next = packetize(8, b"next frame");
            let feed = feed_all(&mut a, &next);
            if n != 1 {
                assert!(feed.keyframe, "asks for keyframe {size}");
            }
        }
    }

    #[test]
    fn duplicate_single_packet_rescues_its_own_loss() {
        let data = vec![9u8; 300];
        let packets = packetize(1, &data);
        let mut a = VideoAssembler::new();
        let feed = feed_all(&mut a, &[packets[1].clone()]);
        assert!(feed.frame.as_deref() == Some(&data[..]));
    }
}
