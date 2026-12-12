//! Synthetic test capture for headless E2E testing: an animated test pattern
//! instead of the real screen. Keeps DuplicateOutput free for whatever else
//! may be duplicating the desktop (WorkBuddy's own capture, OBS, ...), so the
//! full UDP+FEC+decoder chain can be exercised deterministically anywhere.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;

use super::{Capture, CaptureRequest, Frame, FrameSlot, InputSink};
use crate::protocol::{MouseEvent, Touch};

pub fn start(req: &CaptureRequest) -> Result<Capture> {
    let w = req.width.max(320) & !1;
    let h = req.height.max(240) & !1;
    let fps = if req.fps > 0 { req.fps.clamp(5, 60) } else { 30 };
    log::info!("synthetic test capture: {w}x{h} @ {fps}fps");

    let slot = Arc::new(FrameSlot::default());
    let running = req
        .stop
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
    let gen_slot = slot.clone();
    let gen_run = running.clone();
    let frame_ms = Duration::from_millis((1000.0 / fps as f64).round() as u64);
    let _ = std::thread::Builder::new().name("testsrc".into()).spawn(move || {
        let mut t: u64 = 0;
        while gen_run.load(Ordering::Relaxed) {
            gen_slot.put(render(w, h, t));
            t += 1;
            std::thread::sleep(frame_ms);
        }
    })?;

    Ok(Capture {
        frames: slot,
        input: Arc::new(Mutex::new(Box::new(TestSink::default()) as Box<dyn InputSink>)),
        cursor: None,
        cursor_hidden: Arc::new(AtomicBool::new(false)),
        stop: Some(Box::new(move || running.store(false, Ordering::Relaxed))),
    })
}

/// An animated pattern: scrolling gradient (colour drift), a sweeping white
/// bar and a bouncing white square — motion the decoder has to keep up with.
fn render(w: u32, h: u32, t: u64) -> Frame {
    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
    let drift = ((t * 3) % 256) as u8;
    // Sweeping bar: one bright row band moving down the screen.
    let bar_y = ((t * 11) % h as u64) as u32;
    // Bouncing square: centre follows a diagonal ping-pong path.
    let span_x = (w as u64).saturating_sub(160).max(1);
    let span_y = (h as u64).saturating_sub(160).max(1);
    let ping = |x: u64, span: u64| -> u64 {
        let p = x % (2 * span);
        if p < span { p } else { 2 * span - p }
    };
    let sq_x = ping(t * 7, span_x) as u32;
    let sq_y = ping(t * 13, span_y) as u32;
    for y in 0..h {
        let g = ((y as u64 * 255 / h.max(1) as u64) as u32) as u8;
        let bar = y.abs_diff(bar_y) < 20;
        for x in 0..w {
            let i = ((y as usize) * (w as usize) + x as usize) * 4;
            let (b, gg, r) = if bar {
                (255u8, 255u8, 255u8)
            } else {
                (drift, g, ((x as u64 + t * 2) % 256) as u8)
            };
            let (b, gg, r) = if x.abs_diff(sq_x) < 80 && y.abs_diff(sq_y) < 80 {
                (255u8, 255u8, 255u8)
            } else {
                (b, gg, r)
            };
            buf[i] = b;
            buf[i + 1] = gg;
            buf[i + 2] = r;
            buf[i + 3] = 255;
        }
    }
    Frame {
        width: w,
        height: h,
        bgra: buf,
        gpu: None,
    }
}

/// 测试源没有屏幕可注入，但把收到的东西记一笔很有用：排查「客户端是不是
/// 根本没发」时，主机这边有没有这行就是分界线（v0.6.1）。
#[derive(Default)]
struct TestSink {
    mouse: u64,
    key: u64,
}

impl InputSink for TestSink {
    fn touch(&mut self, _touch: Touch) {}
    fn mouse(&mut self, _event: MouseEvent) {
        self.mouse += 1;
        if self.mouse <= 3 || self.mouse % 120 == 0 {
            log::info!("testsrc: mouse input #{}{}", self.mouse, if self.mouse <= 3 { "" } else { " (then every 120th)" });
        }
    }
    fn key(&mut self, keysym: u32, pressed: bool) {
        self.key += 1;
        if self.key <= 8 {
            log::info!("testsrc: key #{}, keysym 0x{keysym:04x}, pressed {pressed}", self.key);
        }
    }
    fn release_all(&mut self) {
        // Nothing to release: the test pattern never injects into the desktop.
    }
}
