use anyhow::{Context, Result};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer};
use openh264::OpenH264API;

use crate::backend::Frame;

/// Software H.264 encoder producing Annex B access units.
pub struct H264Encoder {
    encoder: Encoder,
    yuv: YUVBuffer,
    width: usize,
    height: usize,
    /// Scratch buffer used when the source has odd dimensions.
    cropped: Vec<u8>,
    /// Set by `request_keyframe`, consumed by the next `encode`.
    pending_idr: bool,
}

impl H264Encoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        // H.264 4:2:0 needs even dimensions.
        let width = (width & !1) as usize;
        let height = (height & !1) as usize;
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .skip_frames(false)
            // OpenH264 only uses several cores when a frame is split into
            // slices: about 3x faster on a 2304x1438 desktop with 6 threads.
            .num_threads(encoder_threads())
            .max_slice_len(60_000);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("failed to create H.264 encoder")?;
        Ok(Self {
            encoder,
            yuv: YUVBuffer::new(width, height),
            width,
            height,
            cropped: Vec::new(),
            pending_idr: false,
        })
    }

    /// Size the encoder was built for (always even).
    pub fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    /// True when `frame` can't be fed to this encoder without rebuilding it.
    pub fn needs_rebuild(&self, frame: &Frame) -> bool {
        (frame.width & !1) as usize != self.width || (frame.height & !1) as usize != self.height
    }

    /// Requests an IDR on the next encoded frame without rebuilding anything.
    pub fn request_keyframe(&mut self) {
        self.pending_idr = true;
    }

    pub fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Vec<u8>> {
        let src_w = frame.width as usize;
        let bgra: &[u8] = if src_w == self.width && frame.height as usize == self.height {
            &frame.bgra
        } else {
            // Drop the odd last column/row.
            self.cropped.clear();
            for row in 0..self.height {
                let start = row * src_w * 4;
                self.cropped
                    .extend_from_slice(&frame.bgra[start..start + self.width * 4]);
            }
            &self.cropped
        };
        self.yuv
            .read_bgra8(BgraSliceU8::new(bgra, (self.width, self.height)));
        if force_keyframe || std::mem::take(&mut self.pending_idr) {
            self.encoder.force_intra_frame();
        }
        let bitstream = self
            .encoder
            .encode(&self.yuv)
            .context("H.264 encode failed")?;
        Ok(bitstream.to_vec())
    }
}

/// True when `data` carries an IDR slice (NAL type 5).
///
/// Handles both layouts we meet in practice: Annex B (3- or 4-byte start
/// codes, what the MFTs on this machine emit) and the undelimited
/// length-prefixed layout (4-byte big-endian lengths). Used to know when the
/// GOP we drove the encoder through actually produced a picture the viewer
/// can start from, instead of guessing with a timer.
pub fn has_idr(data: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if i + 3 < data.len() && data[i + 3] & 0x1f == 5 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut off = 0;
    while off + 5 <= data.len() {
        let len = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        if len == 0 || off + 4 + len > data.len() {
            break;
        }
        if data[off + 4] & 0x1f == 5 {
            return true;
        }
        off += 4 + len;
    }
    false
}

fn encoder_threads() -> u16 {
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    (cpus / 2).clamp(2, 8) as u16
}

/// Convert BGRA frame to NV12 (Y plane + interleaved UV plane), writing into
/// a caller-owned buffer so the NVENC path can reuse one allocation per
/// session instead of allocating `width*height*3/2` bytes every frame.
/// NVENC needs NV12 input; MFT path does the same CPU-side conversion.
/// Uses BT.601 limited range (16-235) to match the MFT path in
/// `hw_encoder.rs::bgra_to_nv12` — same colour space so both hardware
/// paths look identical on the viewer.
pub(crate) fn bgra_to_nv12_into(bgra: &[u8], width: usize, height: usize, nv12: &mut Vec<u8>) {
    nv12.resize(width * height * 3 / 2, 0);
    let y_size = width * height;
    for row in 0..height {
        for col in 0..width {
            let off = (row * width + col) * 4;
            let b = bgra[off] as u32;
            let g = bgra[off + 1] as u32;
            let r = bgra[off + 2] as u32;
            // BT.601 limited-range luma (matches hw_encoder.rs).
            let y = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
            nv12[row * width + col] = y;
            // UV (interleaved, 2x2 blocks averaged).
            if row % 2 == 0 && col % 2 == 0 && row + 1 < height && col + 1 < width {
                let uv_off = y_size + (row / 2 * width) + col;
                // Sample the 2x2 block — average chroma, same as MFT path.
                let p00 = off;
                let p01 = off + 4;
                let p10 = off + width * 4;
                let p11 = off + width * 4 + 4;
                let sr = bgra[p00 + 2] as i32
                    + bgra[p01 + 2] as i32
                    + bgra[p10 + 2] as i32
                    + bgra[p11 + 2] as i32;
                let sg = bgra[p00 + 1] as i32
                    + bgra[p01 + 1] as i32
                    + bgra[p10 + 1] as i32
                    + bgra[p11 + 1] as i32;
                let sb = bgra[p00] as i32
                    + bgra[p01] as i32
                    + bgra[p10] as i32
                    + bgra[p11] as i32;
                let u = (((-38 * sr - 74 * sg + 112 * sb + 512) >> 10) + 128) as u8;
                let v = (((112 * sr - 94 * sg - 18 * sb + 512) >> 10) + 128) as u8;
                nv12[uv_off] = u;
                nv12[uv_off + 1] = v;
            }
        }
    }
}

/// Hardware encoder when available, software fallback otherwise. Both feed
/// the same H.264 stream shape, so the network code doesn't care.
pub enum VideoEncoder {
    Sw(H264Encoder),
    #[cfg(windows)]
    Hw(crate::hw_encoder::HwEncoder),
    #[cfg(windows)]
    Nvenc(crate::nvenc::NvencEncoder),
}

impl VideoEncoder {
    /// Build a hardware encoder honouring the viewer's codec preferences.
    /// `want` is the ordered list of codecs the viewer asked for (best first);
    /// H.264 is always the floor because only it has a software path here.
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        want: &[crate::hw_encoder::Codec],
        device: Option<std::sync::Arc<crate::backend::GpuDevice>>,
    ) -> Result<Self> {
        // Texture handover only exists on Windows (see `backend::GpuFrame`).
        #[cfg(not(windows))]
        let _ = device;
        // Try NVENC first (direct FFI, bypasses the MFT layer that ignored
        // force-keyframe on AV1). If every requested codec fails on NVENC,
        // fall back to MFT — then to software.
        #[cfg(windows)]
        {
            // Keep the first NVENC failure reason. With two viewers the GPU's
            // NVENC session limit is the usual cause; surface it in the GUI's
            // "编码方式" tooltip instead of only in a transient log line.
            let mut nvenc_reason: Option<String> = None;
            if crate::nvenc::available() {
                // Capture's device first, because that is what makes the
                // texture handover possible. A hybrid laptop can have the
                // monitor on the integrated GPU while NVENC lives on the
                // discrete one, where that device cannot open a session at
                // all — so fall back to a private device before giving up.
                let mut devices = vec![device.clone()];
                if device.is_some() {
                    devices.push(None);
                }
                for dev in devices {
                    if dev.is_none() && nvenc_reason.is_some() {
                        log::warn!(
                            "NVENC could not use the capture device; retrying on a private one \
                             (frames will be read back to the CPU)"
                        );
                    }
                    for codec in want {
                        match crate::nvenc::NvencEncoder::new(
                            width,
                            height,
                            fps,
                            bitrate_bps,
                            *codec,
                            dev.clone(),
                        ) {
                            Ok(e) => {
                                log::info!(
                                    "NVENC {} encoder: {}",
                                    match codec {
                                        crate::hw_encoder::Codec::H264 => "H.264",
                                        crate::hw_encoder::Codec::H265 => "H.265",
                                        crate::hw_encoder::Codec::Av1 => "AV1",
                                    },
                                    e.name()
                                );
                                return Ok(Self::Nvenc(e));
                            }
                            Err(err) => {
                                let why = format!("{err:#}");
                                log::warn!(
                                    "NVENC {} failed: {}",
                                    match codec {
                                        crate::hw_encoder::Codec::H264 => "H.264",
                                        crate::hw_encoder::Codec::H265 => "H.265",
                                        crate::hw_encoder::Codec::Av1 => "AV1",
                                    },
                                    why
                                );
                                if nvenc_reason.is_none() {
                                    nvenc_reason = Some(why);
                                }
                            }
                        }
                    }
                }
                log::warn!("NVENC unavailable for all requested codecs; trying MFT");
            }
            // The reason matters: a silent fallback hides "another app is holding
            // the NVENC session" behind a bare "software" badge in the GUI.
            match crate::hw_encoder::HwEncoder::new(width, height, fps, bitrate_bps, want) {
                Ok(e) => return Ok(Self::Hw(e)),
                Err(err) => {
                    let mft = format!("{err:#}");
                    log::warn!("hardware encoder unavailable ({mft}); falling back to software");
                    if let Some(nv) = nvenc_reason {
                        // MFT's own last_error (set inside try_new) is less useful
                        // here: report why NVENC failed first, since that is the
                        // preferred path and the session-limit hint lives there.
                        crate::hw_encoder::set_last_error(format!(
                            "NVENC: {nv}；MFT: {mft}"
                        ));
                    }
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = want;
        }
        // Software encoder here is always H.264: openh264 is H.264-only.
        Ok(Self::Sw(H264Encoder::new(width, height, fps, bitrate_bps)?))
    }

    /// The codec this stream is actually carrying. Software fallback is always
    /// H.264; hardware is whatever MFT first answered (AV1 / HEVC / H.264).
    pub fn codec(&self) -> crate::hw_encoder::Codec {
        match self {
            Self::Sw(_) => crate::hw_encoder::Codec::H264,
            #[cfg(windows)]
            Self::Hw(e) => e.codec(),
            #[cfg(windows)]
            Self::Nvenc(e) => e.codec(),
        }
    }

    pub fn new_sw(width: u32, height: u32, fps: u32, bitrate_bps: u32) -> Result<Self> {
        Ok(Self::Sw(H264Encoder::new(width, height, fps, bitrate_bps)?))
    }

    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Sw(e) => e.size(),
            #[cfg(windows)]
            Self::Hw(e) => e.size(),
            #[cfg(windows)]
            Self::Nvenc(e) => e.size(),
        }
    }

    pub fn needs_rebuild(&self, frame: &Frame) -> bool {
        match self {
            Self::Sw(e) => e.needs_rebuild(frame),
            #[cfg(windows)]
            Self::Hw(e) => e.needs_rebuild(frame),
            #[cfg(windows)]
            Self::Nvenc(e) => {
                (frame.width & !1) != e.size().0 || (frame.height & !1) != e.size().1
            }
        }
    }

    pub fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Vec<u8>> {
        match self {
            Self::Sw(e) => {
                if frame.bgra.is_empty() {
                    return Ok(Vec::new());
                }
                e.encode(frame, force_keyframe)
            }
            #[cfg(windows)]
            Self::Hw(e) => {
                if frame.bgra.is_empty() {
                    return Ok(Vec::new());
                }
                e.encode(frame, force_keyframe)
            }
            #[cfg(windows)]
            // `encode_frame` owns reusable crop/NV12 scratch buffers, so the
            // hot path does no per-frame allocation (the old code cloned the
            // whole BGRA frame even when sizes matched, then built a fresh
            // NV12 Vec). See nvenc.rs::encode_frame.
            Self::Nvenc(e) => e.encode_frame(frame, force_keyframe),
        }
    }

    pub fn is_hw(&self) -> bool {
        match self {
            Self::Sw(_) => false,
            #[cfg(windows)]
            Self::Hw(_) => true,
            #[cfg(windows)]
            Self::Nvenc(_) => true,
        }
    }

    /// True when this encoder converts and encodes captured textures without
    /// the frame reaching the CPU. When false, the capture backend has to read
    /// the pixels back (see `backend::GpuFrame::need_pixels`).
    pub fn wants_gpu_input(&self) -> bool {
        match self {
            #[cfg(windows)]
            Self::Nvenc(e) => e.gpu_active(),
            _ => false,
        }
    }

    /// Human-readable name of the encoder feeding the stream: a hardware MFT's
    /// friendly name ("NVIDIA GeForce RTX 4060 Ti AV1 Encoder"), NVENC direct
    /// FFI name, or "openh264" for the software fallback. Shown in the GUI so
    /// the user can verify which codec path was negotiated.
    pub fn encoder_name(&self) -> String {
        match self {
            Self::Sw(_) => "openh264".to_string(),
            #[cfg(windows)]
            Self::Hw(e) => e.name().to_string(),
            #[cfg(windows)]
            Self::Nvenc(e) => e.name(),
        }
    }

    /// Asks for an IDR without tearing the encoder down.
    ///
    /// Software: sets a flag the next `encode` consumes.
    /// Hardware: this method deliberately does nothing, because it is the
    /// `ICodecAPI::SetValue` route that wedges the driver (on the 低配笔电's Intel
    /// it froze the encoder outright; on this NVIDIA the sending loop stopped
    /// producing frames while the rest of the process kept logging). From
    /// v0.3.44 the hardware path gets an IDR through
    /// `encode(frame, force_keyframe = true)` instead, which only marks the
    /// input *sample* - see `HwEncoder::build_sample`.
    pub fn request_keyframe(&mut self) {
        match self {
            Self::Sw(e) => e.request_keyframe(),
            #[cfg(windows)]
            Self::Hw(_) => {}
            #[cfg(windows)]
            Self::Nvenc(_) => {
                // NVENC gets an IDR via encode(frame, force_keyframe=true).
            }
        }
    }

    /// Applies a live bitrate/fps change when the backend supports it;
    /// returns false when the caller must rebuild the encoder instead.
    /// Rebuilding mid-stream costs an IDR and a pipeline stall, which the
    /// viewer sees as a hiccup every time the rate control retunes.
    pub fn set_rate(&mut self, fps: u32, bitrate_bps: u32) -> bool {
        match self {
            Self::Sw(_) => false,
            #[cfg(windows)]
            Self::Hw(e) => {
                e.set_rate(fps, bitrate_bps);
                true
            }
            #[cfg(windows)]
            Self::Nvenc(e) => {
                // NVENC supports changing the rate in-place via
                // nvEncReconfigureEncoder. Only rebuild if the driver rejects it.
                e.set_rate(fps, bitrate_bps)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::has_idr;

    #[test]
    fn idr_detection_annex_b() {
        // SPS, PPS, then an IDR slice (type 5).
        let mut buf = vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce];
        assert!(!has_idr(&buf));
        buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
        assert!(has_idr(&buf));
    }

    #[test]
    fn idr_detection_p_frame_is_not_a_keyframe() {
        // A non-IDR slice (type 1) and an SEI (type 6) must not count.
        let buf = [0, 0, 1, 0x06, 0x05, 0, 0, 1, 0x41, 0x9a];
        assert!(!has_idr(&buf));
    }

    #[test]
    fn idr_detection_length_prefixed() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&3u32.to_be_bytes());
        buf.extend_from_slice(&[0x67, 0x42, 0x00]);
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&[0x65, 0x88]);
        assert!(has_idr(&buf));
        buf.truncate(7);
        assert!(!has_idr(&buf));
    }
}
