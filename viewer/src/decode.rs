//! H.264 解码：GPU 与 CPU 两条路并存，会话开头实测几帧，谁快用谁。
//!
//! 为什么不是"无脑用 GPU"：`--hwdec-test` 在本机量出来的数字是这样的
//! （1280/1920/2560 宽，24 帧平均）：
//!
//! ```text
//!    720p   硬件 2.52 ms   软件 1.85 ms
//!   1080p   硬件 4.79 ms   软件 4.94 ms
//!   1600p   硬件 9.23 ms   软件 12.65 ms
//! ```
//!
//! GPU 解码本身几乎是白送的，贵的是"把画面从显存搬回内存"这一趟：帧越大越
//! 划算，帧小的时候 PCIe 往返的固定开销比软件解码一帧还贵。所以这里不猜，开
//! 会话时两条路各跑几帧、各记一次时间，然后只用赢的那条。装在不同机器上（快
//! CPU、弱核显、4K 屏）都会自己落到对的那一边。

use anyhow::{Context, Result};
use std::time::Instant;

/// The whole zero-copy upload rests on this: `Color32` must be exactly four
/// bytes in R, G, B, A order, or the picture would come out with its channels
/// swapped. A future egui that changes the layout breaks the build here
/// instead of the picture on screen.
const _: () = assert!(std::mem::size_of::<egui::Color32>() == 4);

/// How many frames the two backends both decode before one is chosen. The
/// first two of those are thrown away: texture and view creation happen there.
const TRIAL_FRAMES: u32 = 8;
const WARMUP_FRAMES: u32 = 2;

/// A decoded frame, already in the layout egui uploads.
///
/// `egui::Color32` is four bytes in R, G, B, A order — byte for byte what both
/// decoders produce. Holding the pixels as `Color32` from the start avoids two
/// full passes over a 10 MB frame on every single frame: the copy into a new
/// buffer, and the per-pixel premultiply inside egui's
/// `ColorImage::from_rgba_unmultiplied`.
pub struct VideoFrame {
    pub width: usize,
    pub height: usize,
    pixels: Vec<egui::Color32>,
}

impl VideoFrame {
    /// Hands the pixels over without copying. Both paths always write alpha
    /// 255, so straight and premultiplied alpha are the same picture here.
    pub fn into_color_image(self) -> egui::ColorImage {
        egui::ColorImage::new([self.width, self.height], self.pixels)
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    /// Still measuring both paths.
    Trial,
    Soft,
    Hard,
}

pub struct VideoDecoder {
    soft: openh264::decoder::Decoder,
    /// `Some` once a GPU decoder is open; set back to `None` for good if it
    /// keeps failing.
    hard: Option<crate::hwdec::HwDecoder>,
    /// Hardware was already looked for (once per session — a machine without a
    /// GPU decoder should not be re-probed on every frame).
    tried_hardware: bool,
    /// Size and rate the viewer asked the host for: what a hardware decoder
    /// needs to set up its input type.
    width: u32,
    height: u32,
    fps: u32,
    /// Consecutive hardware failures. One transient hiccup must not cost the
    /// session its GPU, three in a row means it is not coming back.
    failures: u32,
    mode: Mode,
    /// Timings collected during the trial, in milliseconds.
    trial_frames: u32,
    soft_ms: f64,
    hard_ms: f64,
}

impl VideoDecoder {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        let soft = openh264::decoder::Decoder::with_api_config(
            openh264::OpenH264API::from_source(),
            openh264::decoder::DecoderConfig::new(),
        )
        .context("无法初始化 H.264 解码器")?;
        Ok(Self {
            soft,
            hard: None,
            tried_hardware: false,
            width,
            height,
            fps,
            failures: 0,
            mode: Mode::Trial,
            trial_frames: 0,
            soft_ms: 0.0,
            hard_ms: 0.0,
        })
    }

    /// Feeds one access unit (Annex B). Returns a frame when one is complete.
    pub fn decode(&mut self, annex_b: &[u8]) -> Result<Option<VideoFrame>> {
        self.ensure_backend();

        if self.hard.is_none() {
            return self.decode_soft(annex_b);
        }

        // Hardware transforms are not meant to be driven from a thread other
        // than the one that created them. Right now only the read thread
        // decodes; this makes that a checked fact instead of an assumption.
        if !self.hard.as_ref().expect("checked").on_owner_thread() {
            return self.decode_soft(annex_b);
        }

        match self.mode {
            Mode::Soft => self.decode_soft(annex_b),
            Mode::Trial => self.trial(annex_b),
            Mode::Hard => self.decode_hard(annex_b),
        }
    }

    /// Both backends, timed, until one has clearly won.
    ///
    /// Running both for eight frames costs a few milliseconds once per
    /// session and removes the guesswork: the answer depends on the frame
    /// size, the CPU and how fast this machine's PCIe readback is.
    fn trial(&mut self, annex_b: &[u8]) -> Result<Option<VideoFrame>> {
        let started = Instant::now();
        let soft = self.decode_soft(annex_b)?;
        let soft_ms = started.elapsed().as_secs_f64() * 1000.0;

        let started = Instant::now();
        let hard = self.decode_hard(annex_b)?;
        let hard_ms = started.elapsed().as_secs_f64() * 1000.0;

        if self.trial_frames >= WARMUP_FRAMES {
            self.soft_ms += soft_ms;
            self.hard_ms += hard_ms;
        }
        self.trial_frames += 1;

        if self.trial_frames >= TRIAL_FRAMES {
            let measured = (self.trial_frames - WARMUP_FRAMES).max(1) as f64;
            let soft_avg = self.soft_ms / measured;
            let hard_avg = self.hard_ms / measured;
            if hard_avg < soft_avg {
                self.mode = Mode::Hard;
                log::info!(
                    "解码实测：硬件 {hard_avg:.2} ms/帧，软件 {soft_avg:.2} ms/帧 → 用硬件"
                );
            } else {
                self.mode = Mode::Soft;
                log::info!(
                    "解码实测：硬件 {hard_avg:.2} ms/帧，软件 {soft_avg:.2} ms/帧 → 用软件（GPU 回读不比软解便宜）"
                );
                // Nothing keeps feeding the GPU decoder from here on, and an
                // idle decoder holding surfaces is pure waste.
                self.hard = None;
            }
        }

        // Prefer the GPU picture while measuring: it is the one whose latency
        // would be paid in the common case (big frames).
        if self.hard.is_some() && hard.is_some() {
            return Ok(hard);
        }
        Ok(soft.or(hard))
    }

    fn decode_hard(&mut self, annex_b: &[u8]) -> Result<Option<VideoFrame>> {
        let Some(hard) = self.hard.as_mut() else {
            return Ok(None);
        };
        match hard.decode(annex_b) {
            Ok(frame) => {
                self.failures = 0;
                Ok(frame.map(|d| VideoFrame {
                    width: d.width,
                    height: d.height,
                    pixels: d.pixels,
                }))
            }
            Err(e) => {
                self.failures += 1;
                if self.failures >= 3 {
                    log::warn!("硬件解码连续失败，本会话改用软件解码：{e:#}");
                    self.hard = None;
                    self.mode = Mode::Soft;
                    // The software decoder has not seen these access units, so
                    // it needs a keyframe before it can produce a picture; the
                    // read loop asks for one on the next failed frame.
                } else {
                    log::debug!("硬件解码这一帧失败（{}/3）：{e:#}", self.failures);
                }
                // This access unit is already half-consumed; feeding it to
                // OpenH264 as well could decode garbage.
                Ok(None)
            }
        }
    }

    fn ensure_backend(&mut self) {
        if self.tried_hardware {
            return;
        }
        self.tried_hardware = true;
        if matches!(
            std::env::var("SMON_HWDEC").as_deref(),
            Ok("0") | Ok("off") | Ok("soft") | Ok("false")
        ) {
            log::info!("SMON_HWDEC 关掉了硬件解码，使用 OpenH264");
            self.mode = Mode::Soft;
            return;
        }
        // Opened here rather than in `connect` on purpose: this runs on the
        // read thread, and the decoder has to live on one thread.
        match crate::hwdec::HwDecoder::open(self.width, self.height, self.fps) {
            Ok(hard) => {
                log::info!(
                    "解码器候选：{}（硬件，{}x{}），先和软件解码比几帧",
                    hard.name(),
                    self.width,
                    self.height
                );
                self.hard = Some(hard);
            }
            Err(e) => {
                log::info!("硬件解码不可用（{e:#}），改用 OpenH264 软件解码");
                self.mode = Mode::Soft;
            }
        }
    }

    fn decode_soft(&mut self, annex_b: &[u8]) -> Result<Option<VideoFrame>> {
        use openh264::formats::YUVSource;
        let Some(yuv) = self.soft.decode(annex_b).context("解码出错")? else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        if width == 0 || height == 0 {
            return Ok(None);
        }
        // 不先 memset 成黑色再整块覆盖（v0.8.9）：1920x1200 一帧要白写
        // 9 MB，60 fps 就是 550 MB/s 的无效内存带宽，正好压在"每帧多少
        // 毫秒"的预算里、也是抖动的一个来源。`write_rgba8` 会写满每一个
        // 像素的四个通道，所以下面那次 `set_len` 之后不留任何未初始化字节。
        let mut pixels: Vec<egui::Color32> = Vec::with_capacity(width * height);
        // Sound: `Color32` 是四个 `u8`，任何位型都合法；容量已按同样的
        // 像素数预留，长度补到容量之前不读任何字节。
        unsafe { pixels.set_len(width * height) };
        let bytes = unsafe {
            std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), width * height * 4)
        };
        yuv.write_rgba8(bytes);
        Ok(Some(VideoFrame {
            width,
            height,
            pixels,
        }))
    }
}
