//! Headless test mode: `extendo-viewer --auto-connect [host]:port`.
//!
//! Connects to the host, streams for a few seconds while sending mouse
//! input, prints the negotiated settings and exits. Only meant for local
//! loopback testing (it auto-trusts the host's fingerprint).

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::net;
use crate::protocol::{
    ClientHello, FLAG_CURSOR_CHANNEL, FLAG_CURSOR_OVERLAY, FLAG_UDP_INPUT, FLAG_UDP_VIDEO,
    MouseEvent, VIDEO_OVER_UDP,
};

pub fn run(arg: &str) -> eframe::Result {
    if let Err(e) = stream(arg) {
        eprintln!("FAIL: {e:#}");
        std::process::exit(1);
    }
    Ok(())
}

fn stream(arg: &str) -> Result<()> {
    let (host, port) = match arg.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().context("bad port")?),
        None => (arg.to_string(), crate::protocol::DEFAULT_PORT),
    };
    if host.parse::<std::net::IpAddr>().is_err() && host != "localhost" {
        anyhow::bail!("--auto-connect expects an IP address");
    }
    // Pin the host's certificate like the GUI does after the user confirms.
    let planned = net::Host::new(host.clone(), port, "headless-test");
    let (fingerprint, _reached, _reached_port, _resolved) = net::probe(&planned)?;
    let mut trust = crate::tls::TrustStore::load();
    trust.trust(&fingerprint)?;

    let hello = ClientHello {
        width: 1280,
        height: 720,
        dpi: 96,
        flags: FLAG_CURSOR_OVERLAY
            | FLAG_CURSOR_CHANNEL
            | FLAG_UDP_INPUT
            | if VIDEO_OVER_UDP { FLAG_UDP_VIDEO } else { 0 },
        fps: 30,
        bitrate_kbps: 25_000,
        name: "headless-test".into(),
        device_id: crate::tls::device_id(),
        // `SMON_SCREEN=primary|secondary` picks a monitor; anything else (or
        // unset) lets the host choose, which is what the tests used to do.
        screen: match std::env::var("SMON_SCREEN").unwrap_or_default().as_str() {
            "primary" => crate::protocol::SCREEN_PRIMARY,
            "secondary" => crate::protocol::SCREEN_SECONDARY,
            _ => crate::protocol::SCREEN_AUTO,
        },
    };
    let session = net::connect(&planned, "headless-test", &hello)?;
    eprintln!(
        "connected: {}x{} codec {} udp_port {} (protocol v{})",
        session.hello.width,
        session.hello.height,
        session.hello.codec,
        session.hello.udp_port,
        session.hello.version
    );
    // 地址表（v0.5.6 观看端）：主机在 server hello 之后会报一次，这里打印出来，
    // 无头测试就能验证「用 IPv4 连也能拿到 IPv6」这条路真的通了。
    std::thread::sleep(Duration::from_millis(400));
    match session.take_host_addrs() {
        Some((name, list)) => eprintln!(
            "host reports name {name:?} and {} address(es): {}",
            list.len(),
            list.iter()
                .map(|(_, a)| a.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => eprintln!("host sent no address list"),
    }

    // Wiggle the mouse over the stream while frames arrive.
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut frames = 0u64;
    let mut t = 0.0f32;
    while Instant::now() < deadline {
        while let Ok(frame) = session.frames.try_recv() {
            frames += 1;
            let _ = frame;
        }
        t += 0.1;
        session.send_mouse(MouseEvent::MoveTo {
            x: 0.5 + 0.3 * t.sin(),
            y: 0.5 + 0.3 * (t * 1.7).cos(),
        });
        std::thread::sleep(Duration::from_millis(50));
    }
    while let Ok(_frame) = session.frames.try_recv() {
        frames += 1;
    }
    session.close();
    eprintln!("OK: received {frames} frames in 6 s");
    Ok(())
}
