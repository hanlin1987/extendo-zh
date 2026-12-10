//! Synthetic host for reproducing viewer-side protocol issues without a real
//! screen capture. Sends fake video at high volume while reading client input.
//!
//! Reuses the host's TLS and protocol code verbatim via `#[path]` modules.

use std::io::{BufReader, BufWriter, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[path = "../../../host/src/tls.rs"]
mod tls;
#[path = "../../../host/src/protocol.rs"]
mod protocol;
mod backend;

use protocol::{read_client_hello, read_client_message, write_auth, write_server_hello, write_video,
               ClientMessage, MSG_VIDEO};

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(52030);
    let identity = Arc::new(tls::load_identity()?);
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    log::info!("stress host listening on 127.0.0.1:{port}");
    for stream in listener.incoming() {
        let stream = stream?;
        let identity = identity.clone();
        thread::spawn(move || {
            if let Err(e) = serve(stream, identity) {
                log::warn!("session ended: {e:#}");
            }
        });
    }
    Ok(())
}

fn serve(stream: std::net::TcpStream, identity: Arc<tls::Identity>) -> anyhow::Result<()> {
    let (tls_reader, tls_writer) = tls::accept(stream, identity.config.clone())?;
    let mut reader = BufReader::new(tls_reader);
    let hello = read_client_hello(&mut reader)?;
    log::info!("hello: {} {}x{} dpi={} v{}", hello.name, hello.width, hello.height, hello.dpi, hello.version);
    write_auth(&mut BufWriter::new(tls_writer.clone()), protocol::AUTH_OK)?;

    let out = Arc::new(std::sync::Mutex::new(BufWriter::with_capacity(64 * 1024, tls_writer.clone())));
    // Video thread: ~120 KB access units at 40 fps.
    {
        let out = out.clone();
        let (w, h) = (hello.width, hello.height);
        thread::spawn(move || {
            let mut pts: u64 = 0;
            let mut payload = vec![0u8; 120 * 1024];
            for (i, b) in payload.iter_mut().enumerate() {
                *b = (i * 7 + i / 64) as u8;
            }
            let start = Instant::now();
            let mut frames = 0u64;
            {
                let mut wtr = out.lock().unwrap();
                if write_server_hello(&mut *wtr, 4, w, h).is_err() {
                    return;
                }
                let _ = wtr.flush();
            }
            loop {
                let mut wtr = out.lock().unwrap();
                pts = start.elapsed().as_micros() as u64;
                if write_video(&mut *wtr, pts, &payload).is_err() {
                    log::info!("video thread: write failed, ending");
                    return;
                }
                if wtr.flush().is_err() {
                    log::info!("video thread: flush failed, ending");
                    return;
                }
                drop(wtr);
                frames += 1;
                if frames % 100 == 0 {
                    log::info!("sent {frames} video frames");
                }
                thread::sleep(Duration::from_millis(25));
            }
        });
    }

    // Input reader: the thing under test. Read raw bytes and validate the
    // framing manually so we can hexdump the exact moment it goes wrong.
    let mut count: u64 = 0;
    let mut raw: Vec<u8> = Vec::new();
    let started = Instant::now();
    let mut scratch = [0u8; 4096];
    loop {
        // Pull whatever plaintext is available.
        let n = reader.read(&mut scratch)?;
        if n == 0 {
            log::error!("CLIENT EOF after {count} messages");
            return Ok(());
        }
        raw.extend_from_slice(&scratch[..n]);
        // Consume complete messages; dump when framing breaks.
        while raw.len() >= 5 {
            let len = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
            let kind = raw[0];
            let ok = matches!(kind, 10 | 11 | 12 | 13 | 20 | 30 | 31 | 32) && len < 1 << 20;
            if !ok {
                log::error!("BAD FRAME after {count} messages / {} ms: kind={kind:#04x} len={len} raw[:64]={:02x?}",
                    started.elapsed().as_millis(), &raw[..raw.len().min(64)]);
                return Ok(());
            }
            if raw.len() < 5 + len {
                break;
            }
            raw.drain(..5 + len);
            count += 1;
            if count % 200 == 0 {
                log::info!("read {count} client messages in {} ms", started.elapsed().as_millis());
            }
        }
    }
}

fn msg_type(m: &ClientMessage) -> u8 {
    match m {
        ClientMessage::Touch(_) => 10,
        ClientMessage::KeyframeRequest => 11,
        ClientMessage::Mouse(_) => 12,
        ClientMessage::Key { .. } => 13,
        ClientMessage::Clipboard(_) => 20,
        ClientMessage::FileBegin { .. } => 30,
        ClientMessage::FileData { .. } => 31,
        ClientMessage::FileEnd { .. } => 32,
        ClientMessage::Unknown(t) => *t,
    }
}

// Keep MSG_VIDEO import used.
#[allow(dead_code)]
const _VIDEO: u8 = MSG_VIDEO;
