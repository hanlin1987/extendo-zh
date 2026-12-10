//! Video over UDP (the Sunshine path): frames are split into MTU-sized data
//! shards, grouped into Reed-Solomon blocks of at most 128 data shards, and
//! each block carries ~25% parity shards (capped at 20). Any `parity` lost
//! datagrams per block are reconstructed at the viewer; no retransmission,
//! no TCP video on this path.
//!
//! Packet header (17 bytes, big-endian):
//! `u8 magic | u32 frame_id | u32 total_len | u16 data_count | u16 shard_idx
//!  | u8 parity_count | u8 block_idx | u16 payload_len | payload`
//!
//! `data_count`/`parity_count` describe the shard's own block; data shards
//! come first, parity follows. A frame with `frame_id == 0` is a heartbeat.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::Result;
use log::info;

use crate::reed_solomon::RsCoder;

const MAGIC: u8 = 0x56; // 'V'
/// Payload budget: a 17-byte header keeps the datagram within one MTU.
pub const PAYLOAD_MAX: usize = 1400;
const HEADER: usize = 17;
/// Data shards per Reed-Solomon block (a 255-shard RS code is the field
/// limit; 128 data + 32 parity stays far inside it and bounds decode cost).
const MAX_DATA_SHARDS: usize = 128;
const MAX_PARITY_SHARDS: usize = 20;

fn parity_for(data: usize) -> usize {
    ((data + 3) / 4).clamp(1, MAX_PARITY_SHARDS)
}

/// Cached RS coders keyed by (data, parity) — building one costs a matrix
/// inversion, and the shape repeats for every frame of a session.
fn coder_for(data: usize, parity: usize) -> Arc<RsCoder> {
    static CODERS: OnceLock<Mutex<HashMap<(usize, usize), Arc<RsCoder>>>> = OnceLock::new();
    let map = CODERS.get_or_init(|| Mutex::new(HashMap::new()));
    map.lock()
        .unwrap()
        .entry((data, parity))
        .or_insert_with(|| Arc::new(RsCoder::new(data, parity)))
        .clone()
}

use std::sync::OnceLock;

/// Splits one encoded access unit into RS-protected datagrams. Data shards
/// are zero-padded to a uniform length (RS needs equal-width shards); the
/// frame's true length rides in the header so the viewer can strip padding.
pub fn packetize(frame_id: u32, data: &[u8]) -> Vec<Vec<u8>> {
    let n = data.len().div_ceil(PAYLOAD_MAX).max(1);
    let mut packets = Vec::with_capacity(n + 8);
    for block_idx in 0..n.div_ceil(MAX_DATA_SHARDS) {
        let from = block_idx * MAX_DATA_SHARDS;
        let to = (from + MAX_DATA_SHARDS).min(n);
        let data_count = to - from;
        let parity_count = parity_for(data_count);
        // Uniform shard width: pad every shard to PAYLOAD_MAX.
        let mut shards: Vec<Vec<u8>> = Vec::with_capacity(data_count);
        for i in from..to {
            let s = i * PAYLOAD_MAX;
            let e = (s + PAYLOAD_MAX).min(data.len());
            let mut shard = data[s..e].to_vec();
            shard.resize(PAYLOAD_MAX, 0);
            shards.push(shard);
        }
        let coder = coder_for(data_count, parity_count);
        for p in coder.encode(&shards) {
            shards.push(p);
        }
        for (i, shard) in shards.into_iter().enumerate() {
            packets.push(build(
                frame_id,
                data.len(),
                data_count,
                i,
                parity_count,
                block_idx,
                &shard,
            ));
        }
    }
    packets
}

fn build(
    frame_id: u32,
    total_len: usize,
    data_count: usize,
    shard_idx: usize,
    parity_count: usize,
    block_idx: usize,
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(HEADER + payload.len());
    p.push(MAGIC);
    p.extend_from_slice(&frame_id.to_be_bytes());
    p.extend_from_slice(&(total_len as u32).to_be_bytes());
    p.extend_from_slice(&(data_count as u16).to_be_bytes());
    p.extend_from_slice(&(shard_idx as u16).to_be_bytes());
    p.push(parity_count as u8);
    p.push(block_idx as u8);
    p.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    p.extend_from_slice(payload);
    p
}

fn heartbeat() -> Vec<u8> {
    build(0, 0, 0, 0, 0, 0, &[])
}

/// Token bucket that spreads a frame's datagrams over the wire instead of
/// pushing the whole thing at the socket in one go.
///
/// v0.3.10. A 1080p keyframe is ~100 KiB, i.e. 70 datagrams back to back. Sent
/// in one burst they hit the WiFi driver's transmit queue at once; the queue
/// overflows, the tail of the keyframe is gone, and the viewer sits on a
/// half-received frame that no parity shard can complete — every reference
/// after it is then wrong, which is what "花屏" looked like. Paced at the
/// negotiated rate the same keyframe takes ~100 ms and arrives intact.
struct Pacer {
    rate: f64,
    tokens: f64,
    cap: f64,
    last: std::time::Instant,
}

impl Pacer {
    fn new() -> Self {
        Self {
            rate: 0.0,
            tokens: 0.0,
            cap: 0.0,
            last: std::time::Instant::now(),
        }
    }

    fn set_rate(&mut self, bps: u32) {
        self.rate = bps as f64 / 8.0;
        // 25 ms of burst: a normal frame leaves immediately, a keyframe is
        // spread out.
        self.cap = (self.rate * 0.025).max(4096.0);
        self.tokens = self.cap;
        self.last = std::time::Instant::now();
    }

    fn pace(&mut self, bytes: usize) {
        if self.rate <= 0.0 {
            return;
        }
        let now = std::time::Instant::now();
        self.tokens =
            (self.tokens + now.duration_since(self.last).as_secs_f64() * self.rate).min(self.cap);
        self.last = now;
        self.tokens -= bytes as f64;
        let mut guard = 0;
        while self.tokens < 0.0 && guard < 400 {
            guard += 1;
            let wait = (-self.tokens / self.rate).min(0.004);
            std::thread::sleep(std::time::Duration::from_secs_f64(wait));
            let now = std::time::Instant::now();
            self.tokens = (self.tokens
                + now.duration_since(self.last).as_secs_f64() * self.rate)
                .min(self.cap);
            self.last = now;
        }
    }
}

/// Sends encoded frames over UDP to the connected viewer. Frames arriving
/// before the viewer reports its receive port are held (the first one is a
/// keyframe worth keeping) instead of being lost.
#[derive(Clone)]
pub struct VideoSender {
    tx: Arc<SyncSender<Vec<u8>>>,
    target: Arc<Mutex<Option<SocketAddr>>>,
    /// True while the target was learned from a probe datagram: the NAT-mapped
    /// return address beats the TCP peer IP, so MSG_UDP_VIDEO must not
    /// overwrite it for the rest of the session.
    from_probe: Arc<std::sync::atomic::AtomicBool>,
    /// Frames thrown away because the send queue was full (the link is
    /// slower than the encoder). Counted so the log can tell "the host
    /// dropped it" from "the WiFi dropped it" — the two look identical to
    /// the viewer's frame-loss counter.
    dropped: Arc<std::sync::atomic::AtomicU64>,
    /// Set when the viewer gave up on UDP video (MSG_UDP_VIDEO_OFF): its
    /// network cannot carry the datagrams, so the stream falls back to TCP
    /// instead of showing a black screen.
    fallback: Arc<std::sync::atomic::AtomicBool>,
    /// Wire budget in bits per second, used by the send pacer. 0 disables
    /// pacing (legacy callers that never tune).
    wire_rate: Arc<AtomicU32>,
}

impl VideoSender {
    pub fn new() -> Self {
        let (tx, rx) = sync_channel::<Vec<u8>>(30);
        let target = Arc::new(Mutex::new(None));
        let t = target.clone();
        let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let dropped_thread = dropped.clone();
        let wire_rate = Arc::new(AtomicU32::new(0));
        let wire_thread = wire_rate.clone();
        thread::Builder::new()
            .name("udp-video".into())
            .spawn(move || {
                let socket = match bind_udp() {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("UDP video disabled (can't bind): {e}");
                        return;
                    }
                };
                let frame_id = AtomicU32::new(1);
                let mut held: Option<Vec<u8>> = None;
                let mut stat = SendStat::default();
                let mut stat_at = std::time::Instant::now();
                let mut pacer = Pacer::new();
                loop {
                    let want_rate = wire_thread.load(Ordering::Relaxed);
                    if want_rate > 0 && (pacer.rate - want_rate as f64 / 8.0).abs() > 1024.0 {
                        pacer.set_rate(want_rate);
                    }
                    match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                        Ok(data) => {
                            let Some(addr) = t.lock().unwrap().clone() else {
                                if held.is_none() {
                                    held = Some(data);
                                }
                                continue;
                            };
                            if let Some(f) = held.take() {
                                let id = frame_id.fetch_add(1, Ordering::Relaxed);
                                send_frame(&socket, addr, id, &f, &mut stat, &mut pacer);
                            }
                            let id = frame_id.fetch_add(1, Ordering::Relaxed);
                            send_frame(&socket, addr, id, &data, &mut stat, &mut pacer);
                            if stat_at.elapsed() >= std::time::Duration::from_secs(5) {
                                log::info!(
                                    "UDP video: {} frames / {} datagrams sent, {} send failures, {} dropped at the sender in 5s",
                                    stat.frames, stat.packets, stat.fails,
                                    dropped_thread.load(Ordering::Relaxed)
                                );
                                dropped_thread.store(0, Ordering::Relaxed);
                                stat = SendStat::default();
                                stat_at = std::time::Instant::now();
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let addr = t.lock().unwrap().clone();
                            if let Some(addr) = addr {
                                // Flush a frame held before the viewer's port
                                // was known. On a static desktop no further
                                // frame ever arrives, so without this the
                                // held keyframe never leaves and the viewer
                                // stares at a black screen until it gives up
                                // (v0.3.5's "can't connect"). The heartbeat
                                // below keeps the link alive; this makes the
                                // picture actually show up.
                                if let Some(f) = held.take() {
                                    let id = frame_id.fetch_add(1, Ordering::Relaxed);
                                    send_frame(&socket, addr, id, &f, &mut stat, &mut pacer);
                                }
                                // Heartbeat: lets the client tell a silent link
                                // from a static screen (it treats a stream with
                                // no datagrams for 3s as dead and reconnects).
                                let _ = socket.send_to(&heartbeat(), addr);
                            }
                            if stat_at.elapsed() >= std::time::Duration::from_secs(5) {
                                log::info!(
                                    "UDP video: {} frames / {} datagrams sent, {} send failures, {} dropped at the sender in 5s",
                                    stat.frames, stat.packets, stat.fails,
                                    dropped_thread.load(Ordering::Relaxed)
                                );
                                dropped_thread.store(0, Ordering::Relaxed);
                                stat = SendStat::default();
                                stat_at = std::time::Instant::now();
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .ok();
        Self {
            tx: Arc::new(tx),
            target,
            from_probe: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dropped,
            fallback: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            wire_rate,
        }
    }

    /// Tells the sender the budget it may put on the wire. Callers pass the
    /// *negotiated* rate (what the viewer asked for), not the encoder's
    /// target: the pacer's job is to keep the socket smooth, and the parity
    /// shards are part of what the link has to carry.
    pub fn set_wire_rate(&self, bps: u32) {
        // 20% above the negotiated rate: the pacer exists to smooth spikes,
        // not to become a second rate limiter (the encoder's CBR sets the
        // long-run average), and a keyframe must not linger behind it.
        self.wire_rate.store(bps / 5 * 6, Ordering::Relaxed);
    }

    /// The viewer's video-receive endpoint. IPv4 targets are mapped into the
    /// dual-stack IPv6 socket. `probe` marks the address as learned from real
    /// traffic (authoritative until cleared).
    pub fn set_target(&self, ip: IpAddr, port: u16) {
        self.set_target_inner(ip, port);
        self.from_probe.store(false, Ordering::Relaxed);
    }

    /// Like `set_target`, but remembers the address came from a probe
    /// datagram so the TCP-peer fallback cannot overwrite it.
    pub fn set_target_probe(&self, ip: IpAddr, port: u16) {
        self.set_target_inner(ip, port);
        self.from_probe.store(true, Ordering::Relaxed);
    }

    fn set_target_inner(&self, ip: IpAddr, port: u16) {
        let addr = SocketAddr::new(
            match ip {
                IpAddr::V4(v4) => IpAddr::V6(v4.to_ipv6_mapped()),
                other => other,
            },
            port,
        );
        self.fallback.store(false, Ordering::Relaxed);
        let previous = self.target.lock().unwrap().replace(addr);
        // Only a real change is worth a line: callers re-assert the same
        // endpoint on every probe, and one log line per frame buried the rest
        // of the diagnostics.
        if previous != Some(addr) {
            info!("video streaming over UDP to {addr} (Reed-Solomon FEC)");
        }
    }

    /// The viewer's current receive endpoint, if known.
    pub fn target(&self) -> Option<SocketAddr> {
        *self.target.lock().unwrap()
    }

    /// True when the target was learned from a probe datagram.
    pub fn from_probe(&self) -> bool {
        self.from_probe.load(Ordering::Relaxed)
    }

    /// Whether the viewer's receive endpoint is known (and reachable).
    pub fn has_target(&self) -> bool {
        self.target.lock().unwrap().is_some()
    }

    /// Stops UDP video (session teardown or a viewer that asked for it).
    pub fn clear_target(&self) {
        let mut t = self.target.lock().unwrap();
        if t.is_some() {
            info!("UDP video disabled by viewer; video moves to TCP");
        }
        *t = None;
        self.from_probe.store(false, Ordering::Relaxed);
        self.fallback.store(true, Ordering::Relaxed);
    }

    /// True when the viewer asked for TCP video: its network never delivered
    /// a single datagram, so there is nothing to be gained by insisting.
    pub fn tcp_fallback(&self) -> bool {
        self.fallback.load(Ordering::Relaxed)
    }

    /// Non-blocking: a backed-up link drops whole frames instead of queueing
    /// latency; the client will ask for a keyframe.
    pub fn send(&self, data: &[u8]) {
        match self.tx.try_send(data.to_vec()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

fn send_frame(
    socket: &UdpSocket,
    addr: SocketAddr,
    frame_id: u32,
    data: &[u8],
    stat: &mut SendStat,
    pacer: &mut Pacer,
) -> bool {
    for pkt in packetize(frame_id, data) {
        let mut tries = 0u32;
        // Spend the datagram's bytes out of the pacing budget first: the
        // socket then sees a smooth stream at the negotiated rate instead of
        // one frame at a time as fast as the loop can go.
        pacer.pace(pkt.len());
        loop {
            match socket.send_to(&pkt, addr) {
                Ok(_) => break,
                Err(e)
                    if tries < 30
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                {
                    // Send buffer momentarily full: wait for the receiver
                    // to drain instead of truncating the frame mid-way —
                    // a truncated frame can never reassemble.
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(e) => {
                    log::warn!("UDP send to {addr} failed: {e}");
                    return false;
                }
            }
        }
        stat.packets += 1;
    }
    stat.frames += 1;
    true
}

#[derive(Default)]
struct SendStat {
    frames: u64,
    packets: u64,
    fails: u64,
}

/// Dual-stack UDP socket on an ephemeral port (IPv4 targets reach it as
/// v4-mapped addresses).
fn bind_udp() -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket as S2Socket, SockAddr, Type};
    let socket = S2Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    if let Err(e) = socket.set_only_v6(false) {
        log::debug!("can't disable UDP V6ONLY: {e}");
    }
    // Large keyframes go out as 100+ datagrams; a tiny send buffer makes
    // the send thread stall on every one of them.
    if let Err(e) = socket.set_send_buffer_size(1 << 20) {
        log::debug!("can't grow the UDP send buffer: {e}");
    }
    let addr = std::net::SocketAddrV6::new(std::net::Ipv6Addr::UNSPECIFIED, 0, 0, 0);
    socket.bind(&SockAddr::from(addr))?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rd(p: &[u8], off: usize) -> u16 {
        u16::from_be_bytes([p[off], p[off + 1]])
    }

    #[test]
    fn header_shape() {
        let data = vec![7u8; 3000];
        let packets = packetize(9, &data);
        assert_eq!(packets[0][0], MAGIC);
        assert_eq!(packets[0].len(), HEADER + PAYLOAD_MAX);
        let dcount = rd(&packets[0], 9) as usize;
        let pcount = packets[0][13] as usize;
        assert_eq!(dcount, 3);
        assert_eq!(pcount, 1);
        assert_eq!(packets.len(), (dcount + pcount) as usize);
    }

    #[test]
    fn frame_sizes_lossless() {
        for size in [
            1usize,
            300,
            1_399,
            PAYLOAD_MAX,
            PAYLOAD_MAX + 1,
            50_000,
            180_000, // multi-block keyframe
        ] {
            let data: Vec<u8> = (0..size as u32).map(|i| i as u8).collect();
            let packets = packetize(42, &data);
            // Strip the RS padding the way the viewer does: concatenate the
            // data shards in order and truncate to total_len.
            let mut out = Vec::new();
            for p in &packets {
                let idx = rd(p, 11) as usize;
                let dcount = rd(p, 9) as usize;
                if idx < dcount {
                    out.extend_from_slice(&p[HEADER..]);
                }
            }
            out.truncate(size);
            assert_eq!(out, data, "lossless {size}");
        }
    }

    /// The parity shards really repair losses: drop any `parity` datagrams
    /// of one block, run the host-side RS decoder over the rest.
    #[test]
    fn parity_repairs_losses() {
        let size = 60_000;
        let data: Vec<u8> = (0..size as u32).map(|i| i as u8).collect();
        let packets = packetize(7, &data);
        // Group one block's shards (all packets share data_count/parity).
        let dcount = rd(&packets[0], 9) as usize;
        let pcount = packets[0][13] as usize;
        assert!(dcount <= MAX_DATA_SHARDS);
        let mut slots: Vec<Option<Vec<u8>>> = vec![None; dcount + pcount];
        for p in &packets {
            let idx = rd(p, 11) as usize;
            if idx < slots.len() && slots[idx].is_none() {
                slots[idx] = Some(p[HEADER..].to_vec());
            }
        }
        assert_eq!(slots.iter().filter(|s| s.is_some()).count(), slots.len());
        let coder = coder_for(dcount, pcount);
        // Drop up to parity shards, anywhere.
        for first in 0..slots.len() {
            let mut holes = vec![first];
            if pcount > 1 {
                holes.push((first + dcount / 2 + 1) % slots.len());
            }
            if holes.len() > pcount {
                continue;
            }
            let mut damaged = slots.clone();
            for &h in &holes {
                damaged[h] = None;
            }
            assert!(coder.decode(&mut damaged), "decode holes {holes:?}");
            // Rebuild the frame from repaired data shards.
            let mut out = Vec::new();
            for s in damaged.iter().take(dcount) {
                out.extend_from_slice(s.as_ref().unwrap());
            }
            out.truncate(size);
            assert_eq!(out, data, "repaired holes {holes:?}");
        }
    }

    #[test]
    fn single_shard_frame_has_one_parity() {
        let data = vec![9u8; 300];
        let packets = packetize(1, &data);
        assert_eq!(packets.len(), 2);
        assert_eq!(rd(&packets[0], 9), 1); // data_count
        assert_eq!(packets[0][13], 1); // parity_count
        assert_eq!(packets[0][14], 0); // block_idx
        // parity shard = the data itself (RS with one data shard)
        assert_eq!(packets[1][HEADER..], packets[0][HEADER..]);
    }

    #[test]
    fn heartbeat_shape() {
        let hb = heartbeat();
        assert_eq!(hb.len(), HEADER);
        assert_eq!(u32::from_be_bytes([hb[1], hb[2], hb[3], hb[4]]), 0);
    }
}
