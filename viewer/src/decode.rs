//! Software H.264 decoding (the same OpenH264 the host encodes with).

use anyhow::{Context, Result};

/// A decoded frame, ready for the GPU.
pub struct VideoFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub struct VideoDecoder {
    inner: openh264::decoder::Decoder,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        let inner = openh264::decoder::Decoder::with_api_config(
            openh264::OpenH264API::from_source(),
            openh264::decoder::DecoderConfig::new(),
        )
        .context("无法初始化 H.264 解码器")?;
        Ok(Self { inner })
    }

    /// Feeds one access unit (Annex B). Returns a frame when one is complete.
    pub fn decode(&mut self, annex_b: &[u8]) -> Result<Option<VideoFrame>> {
        use openh264::formats::YUVSource;
        let Some(yuv) = self.inner.decode(annex_b).context("解码出错")? else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        if width == 0 || height == 0 {
            return Ok(None);
        }
        let mut rgba = vec![0u8; width * height * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(VideoFrame {
            width,
            height,
            rgba,
        }))
    }
}
