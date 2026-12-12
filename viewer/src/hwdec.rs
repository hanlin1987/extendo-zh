//! 硬件 H.264 解码：Media Foundation 的 GPU 解码器（D3D11VA）+ 视频处理器
//! 转成 BGRA 再回读。
//!
//! 为什么值得做：软件解码（OpenH264，单线程）在 2560×1600 上一帧要 12~20 ms，
//! 30 fps 的预算只有 33 ms，一帧解码就吃掉一半，而且全程占着一个核。GPU 解码
//! 把这一整块搬到显示核心上，剩下的只有色彩转换和一次回读：同一块画面实测在
//! 几毫秒量级，CPU 基本空出来。
//!
//! 链路是这样的（全在一条线上，中间不回 CPU）：
//!
//! ```text
//! Annex-B NAL ──► MF 硬件解码器 ──► NV12 纹理（显存）
//!                                      │ 视频处理器：NV12 → BGRA，顺手裁掉
//!                                      │ 编码器补齐的那几行（1080 → 1088）
//!                                      ▼
//!                                  BGRA 纹理 ──► staging 纹理 ──► Map 回读
//!                                                                  │
//!                                                       R/B 换位后交给 egui
//! ```
//!
//! 失败即退出：任何一步不支持（没有硬件解码器、驱动拒绝 D3D 管理器、输出不是
//! NV12）都返回错误，调用方 `decode.rs` 退回 OpenH264。绝不半途而废地留下一个
//! 会花屏的解码器。

#![cfg(windows)]

use std::mem::ManuallyDrop;

use anyhow::{anyhow, bail, Result};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{TRUE, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample,
    IMFTransform, ICodecAPI, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFStartup, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MFVideoArea,     MFT_CATEGORY_VIDEO_DECODER,
    MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, CODECAPI_AVLowLatencyMode,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

/// One decoded picture, still as raw RGBA bytes laid out the way egui wants
/// them (`Color32` is R,G,B,A in memory). `hwdec` does not build the
/// `VideoFrame` itself: `decode.rs` owns that type.
pub struct Decoded {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<egui::Color32>,
}

pub struct HwDecoder {
    transform: IMFTransform,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    /// Kept alive: the transform holds a reference to the device through it.
    _manager: IMFDXGIDeviceManager,
    /// Built lazily, on the first surface: only then are the real surface
    /// dimensions known, and the video processor has to be created for them.
    download: Option<Download>,
    /// Visible (display) size, from the decoder's output type.
    width: u32,
    height: u32,
    /// Size of the surfaces the decoder actually hands out (usually padded to
    /// a macroblock multiple, e.g. 1088 for 1080).
    surface: (u32, u32),
    fps: u32,
    index: i64,
    /// Filled when the decoder needed an output slot back before it would
    /// accept the next input: that picture is older than the one we return
    /// next, so it is only used when nothing newer arrives.
    pending: Option<(ID3D11Texture2D, u32)>,
    /// Thread that opened the decoder. Media Foundation transforms are not
    /// meant to be driven from several threads, and this one is touched from
    /// the read thread (and, if UDP video is ever enabled, its own thread).
    owner: std::thread::ThreadId,
    name: String,
}

// SAFETY: everything inside is a COM / D3D11 pointer, which windows-rs does
// not mark `Send`. This decoder is opened, driven and dropped on a single
// thread, and `on_owner_thread()` turns that from a promise into a check the
// caller performs before every frame.
unsafe impl Send for HwDecoder {}

impl HwDecoder {
    /// Human name of the decoder that got picked, for the log.
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn size(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    /// True when this instance may be used from the calling thread.
    pub fn on_owner_thread(&self) -> bool {
        std::thread::current().id() == self.owner
    }

    pub fn open(width: u32, height: u32, fps: u32) -> Result<Self> {
        ensure_mf()?;
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| anyhow!("D3D11CreateDevice failed: {e}"))?;
            let device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
            let context = context.ok_or_else(|| anyhow!("no D3D11 context"))?;

            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(|e| anyhow!("MFCreateDXGIDeviceManager failed: {e}"))?;
            let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
            manager
                .ResetDevice(&device, token)
                .map_err(|e| anyhow!("IMFDXGIDeviceManager::ResetDevice failed: {e}"))?;

            let mut last_error = String::new();
            for (i, activate) in hardware_decoders()?.iter().enumerate() {
                match Self::build(activate, &device, &context, &manager, width, height, fps) {
                    Ok(decoder) => return Ok(decoder),
                    Err(e) => {
                        log::debug!("硬件解码器 #{i} 不可用: {e:#}");
                        last_error = format!("{e:#}");
                    }
                }
            }
            bail!("没有可用的硬件 H.264 解码器（{last_error}）")
        }
    }

    unsafe fn build(
        activate: &IMFActivate,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        manager: &IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let name = friendly_name(activate).unwrap_or_else(|| "硬件解码器".into());
        // Async MFTs refuse to be driven by hand until this is cleared, and a
        // hardware decoder is always async.
        if let Ok(attrs) = activate.cast::<IMFAttributes>() {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
        }
        let transform: IMFTransform = activate
            .ActivateObject()
            .map_err(|e| anyhow!("ActivateObject failed: {e}"))?;

        // From here on the decoder owns GPU surfaces: no frame ever goes back
        // into system memory until we ask for it.
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .map_err(|e| anyhow!("MFT_MESSAGE_SET_D3D_MANAGER rejected: {e}"))?;

        let input = input_type(device, width, height, fps)?;
        transform
            .SetInputType(0, &input, 0)
            .map_err(|e| anyhow!("SetInputType(H264 {width}x{height}) failed: {e}"))?;

        let (output, (visible_w, visible_h)) = pick_nv12_output(&transform)?;
        transform
            .SetOutputType(0, &output, 0)
            .map_err(|e| anyhow!("SetOutputType(NV12 {visible_w}x{visible_h}) failed: {e}"))?;

        // Ask for the lowest-latency mode when the decoder knows the knob.
        // Microsoft's H.264 decoder exposes it as a UINT32 flag, not a bool.
        if let Ok(codec) = transform.cast::<ICodecAPI>() {
            if let Err(e) = set_ui32(&codec, &CODECAPI_AVLowLatencyMode, 1) {
                log::debug!("AVLowLatencyMode 不受支持: {e}");
            }
        }

        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| anyhow!("BEGIN_STREAMING failed: {e}"))?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| anyhow!("START_OF_STREAM failed: {e}"))?;

        let _ = device;
        Ok(Self {
            transform,
            context: context.clone(),
            device: device.clone(),
            _manager: manager.clone(),
            download: None,
            width: visible_w,
            height: visible_h,
            surface: (visible_w, visible_h),
            fps,
            index: 0,
            pending: None,
            owner: std::thread::current().id(),
            name,
        })
    }

    /// Feed one access unit and take whatever picture came out.
    pub fn decode(&mut self, annex_b: &[u8]) -> Result<Option<Decoded>> {
        let sample = self.sample(annex_b)?;
        self.feed(sample)?;
        let fresh = self.pull()?;
        match fresh.or_else(|| self.pending.take()) {
            Some((texture, subresource)) => self.to_frame(&texture, subresource).map(Some),
            None => Ok(None),
        }
    }

    fn sample(&mut self, annex_b: &[u8]) -> Result<IMFSample> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(annex_b.len() as u32)
                .map_err(|e| anyhow!("MFCreateMemoryBuffer failed: {e}"))?;
            let mut dst: *mut u8 = std::ptr::null_mut();
            buffer
                .Lock(&mut dst, None, None)
                .map_err(|e| anyhow!("IMFMediaBuffer::Lock failed: {e}"))?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), dst, annex_b.len());
            buffer.Unlock().ok();
            buffer
                .SetCurrentLength(annex_b.len() as u32)
                .map_err(|e| anyhow!("SetCurrentLength failed: {e}"))?;

            let sample =
                MFCreateSample().map_err(|e| anyhow!("MFCreateSample failed: {e}"))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| anyhow!("AddBuffer failed: {e}"))?;
            // Timestamps are cosmetic for a live stream, but some decoders use
            // them to pace their output: give them a steady clock anyway.
            let step = 10_000_000i64 / self.fps.max(1) as i64;
            sample.SetSampleTime(self.index * step).ok();
            sample.SetSampleDuration(step).ok();
            self.index += 1;
            Ok(sample)
        }
    }

    fn feed(&mut self, sample: IMFSample) -> Result<()> {
        for _ in 0..4 {
            match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                Ok(()) => return Ok(()),
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // The decoder wants an output slot back before it takes
                    // more input. Hand back what it has; that picture is older
                    // than anything that comes next, so it only serves as a
                    // fallback if this round produces nothing.
                    self.drain_events();
                    if let Some(picture) = self.pull()? {
                        self.pending = Some(picture);
                    }
                }
                Err(e) => bail!("ProcessInput failed: {e}"),
            }
        }
        bail!("解码器一直拒绝输入")
    }

    /// Takes the newest picture the decoder has ready, discarding older ones
    /// (a live view only ever wants the last one).
    fn pull(&mut self) -> Result<Option<(ID3D11Texture2D, u32)>> {
        let mut newest = None;
        for _ in 0..8 {
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let result =
                unsafe { self.transform.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status) };
            match result {
                Ok(()) => {
                    let sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
                    unsafe { ManuallyDrop::drop(&mut out.pEvents) };
                    if let Some(sample) = sample {
                        // A sample that is not a DXGI surface means this
                        // decoder ignored the D3D manager and decoded on the
                        // CPU. That is not the path we came for, and the
                        // readback below cannot take it — say so instead of
                        // silently producing no picture at all.
                        let picture = texture_of(&sample)?.ok_or_else(|| {
                            anyhow!("解码器交回的是系统内存样本（没有走 GPU）")
                        })?;
                        newest = Some(picture);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The host changed the picture size mid-session.
                    self.renegotiate()?;
                }
                Err(e) => bail!("ProcessOutput failed: {e}"),
            }
        }
        Ok(newest)
    }

    fn renegotiate(&mut self) -> Result<()> {
        unsafe {
            let (output, (width, height)) = pick_nv12_output(&self.transform)?;
            self.transform
                .SetOutputType(0, &output, 0)
                .map_err(|e| anyhow!("SetOutputType after resize failed: {e}"))?;
            if (width, height) != (self.width, self.height) {
                log::info!("流分辨率变化：{}x{} → {width}x{height}", self.width, self.height);
            }
            self.width = width;
            self.height = height;
            // Surfaces will come back in a new size; rebuild on the first one.
            self.download = None;
        }
        Ok(())
    }

    fn drain_events(&self) {
        // Async MFTs queue `METransformNeedInput` / `METransformHaveOutput`
        // events. We poll instead of waiting on them, but the queue must still
        // be emptied or it grows without bound.
        let Ok(generator) = self
            .transform
            .cast::<windows::Win32::Media::MediaFoundation::IMFMediaEventGenerator>()
        else {
            return;
        };
        loop {
            match unsafe {
                generator.GetEvent(windows::Win32::Media::MediaFoundation::MF_EVENT_FLAG_NO_WAIT)
            } {
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    fn to_frame(&mut self, texture: &ID3D11Texture2D, subresource: u32) -> Result<Decoded> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if self.download.is_none() || (desc.Width, desc.Height) != self.surface {
            self.surface = (desc.Width, desc.Height);
            self.download = Some(unsafe {
                Download::new(
                    &self.device,
                    &self.context,
                    desc.Width,
                    desc.Height,
                    self.width,
                    self.height,
                    self.fps,
                )?
            });
        }
        let download = self.download.as_ref().expect("just built");
        let (width, height) = (self.width as usize, self.height as usize);
        let mut pixels: Vec<egui::Color32> = Vec::with_capacity(width * height);
        // Sound: every pixel is written by the copy below before anyone can
        // read the buffer, and `Color32` accepts any bit pattern.
        unsafe { pixels.set_len(width * height) };
        download.read(texture, subresource, &mut pixels)?;
        Ok(Decoded {
            width,
            height,
            pixels,
        })
    }
}

/// NV12 → BGRA on the video processor, plus the staging texture that the
/// finished picture is read back through.
struct Download {
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    staging: ID3D11Texture2D,
    /// Size of the textures (the decoder's coded size, e.g. 1088 rows) and of
    /// the picture inside them (1080). Same numbers unless the codec padded the
    /// frame; when they differ the copy simply stops at the visible edge, which
    /// keeps the blit 1:1 instead of rescaling the whole picture to drop 8 rows.
    surface: (u32, u32),
    /// True when the output is R8G8B8A8, i.e. already byte-identical to
    /// `Color32` and the copy is a plain row memcpy. False means BGRA and every
    /// pixel has to be byte-swapped.
    rgba: bool,
    width: u32,
    height: u32,
}

impl Download {
    unsafe fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        surface_w: u32,
        surface_h: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| anyhow!("ID3D11VideoDevice unavailable: {e}"))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| anyhow!("ID3D11VideoContext unavailable: {e}"))?;
        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        // The processor is told the *surface* size on the input side and the
        // visible size on the output side: the extra rows a decoder pads
        // (1080 → 1088) are dropped by the blit instead of showing up green.
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: surface_w,
            InputHeight: surface_h,
            OutputFrameRate: rate,
            OutputWidth: surface_w,
            OutputHeight: surface_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = video_device
            .CreateVideoProcessorEnumerator(&content)
            .map_err(|e| anyhow!("CreateVideoProcessorEnumerator failed: {e}"))?;
        let processor = video_device
            .CreateVideoProcessor(&enumerator, 0)
            .map_err(|e| anyhow!("CreateVideoProcessor failed: {e}"))?;

        // Ask for RGBA first: it is byte-for-byte what `Color32` holds, so the
        // readback becomes a memcpy instead of a per-pixel swap. Plenty of
        // drivers only offer BGRA as a video-processor render target, so this
        // is a question, not an assumption.
        let mut rgba = false;
        if let Ok(flags) = enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_R8G8B8A8_UNORM) {
            // 2 = D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT
            rgba = flags & 2 != 0;
        }
        let format = if rgba {
            DXGI_FORMAT_R8G8B8A8_UNORM
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        let output = texture(device, surface_w, surface_h, format, false)?;
        let mut out_desc: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC = std::mem::zeroed();
        out_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
        out_desc.Anonymous.Texture2D = D3D11_TEX2D_VPOV { MipSlice: 0 };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        video_device
            .CreateVideoProcessorOutputView(&output, &enumerator, &out_desc, Some(&mut output_view))
            .map_err(|e| anyhow!("CreateVideoProcessorOutputView failed: {e}"))?;
        let output_view =
            output_view.ok_or_else(|| anyhow!("CreateVideoProcessorOutputView returned null"))?;

        let staging = texture(device, surface_w, surface_h, format, true)?;

        Ok(Self {
            context: context.clone(),
            video_device,
            video_context,
            enumerator,
            processor,
            output,
            output_view,
            staging,
            surface: (surface_w, surface_h),
            rgba,
            width,
            height,
        })
    }

    fn read(
        &self,
        nv12: &ID3D11Texture2D,
        subresource: u32,
        pixels: &mut [egui::Color32],
    ) -> Result<()> {
        let trace = std::env::var_os("SMON_HWDEC_TRACE").is_some();
        let t0 = std::time::Instant::now();
        unsafe {
            let mut in_desc: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC = std::mem::zeroed();
            in_desc.FourCC = 0;
            in_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
            in_desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: subresource,
            };
            let mut view: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(nv12, &self.enumerator, &in_desc, Some(&mut view))
                .map_err(|e| anyhow!("CreateVideoProcessorInputView failed: {e}"))?;
            let view = view.ok_or_else(|| anyhow!("CreateVideoProcessorInputView returned null"))?;

            let mut stream: D3D11_VIDEO_PROCESSOR_STREAM = std::mem::zeroed();
            stream.Enable = TRUE;
            stream.OutputIndex = 0;
            stream.InputFrameOrField = 0;
            stream.pInputSurface = ManuallyDrop::new(Some(view));
            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &[stream])
                .map_err(|e| anyhow!("VideoProcessorBlt failed: {e}"))?;

            let dst: ID3D11Resource = self.staging.cast()?;
            let src: ID3D11Resource = self.output.cast()?;
            let t_blt = t0.elapsed();
            self.context.CopyResource(Some(&dst), Some(&src));

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(Some(&dst), 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| anyhow!("Map(staging) failed: {e}"))?;
            let t_map = t0.elapsed();
            self.copy_out(&mapped, pixels);
            let t_copy = t0.elapsed();
            self.context.Unmap(Some(&dst), 0);
            if trace {
                log::debug!(
                    "blt {:.2} ms, map {:.2} ms, copy {:.2} ms, total {:.2} ms",
                    t_blt.as_secs_f64() * 1000.0,
                    (t_map - t_blt).as_secs_f64() * 1000.0,
                    (t_copy - t_map).as_secs_f64() * 1000.0,
                    t_copy.as_secs_f64() * 1000.0
                );
            }
        }
        Ok(())
    }

    /// Copies the finished picture into the egui buffer.
    ///
    /// Two shapes, because the video processor may or may not be able to write
    /// RGBA: when it can, this is a row memcpy. When it can only write BGRA,
    /// red and blue have to be swapped on the way in — done a `u32` at a time so
    /// the compiler can vectorise it, which is several times faster than
    /// touching four bytes per pixel.
    fn copy_out(&self, mapped: &D3D11_MAPPED_SUBRESOURCE, pixels: &mut [egui::Color32]) {
        let (width, height) = (self.width as usize, self.height as usize);
        let (surface_w, surface_h) = (self.surface.0 as usize, self.surface.1 as usize);
        let row = width * 4;
        let bytes = row.min(surface_w * 4);
        let rows = height.min(surface_h);
        debug_assert!(pixels.len() >= width * height);
        unsafe {
            let src = mapped.pData as *const u8;
            let dst = pixels.as_mut_ptr() as *mut u8;
            let src_pitch = mapped.RowPitch as usize;
            if self.rgba {
                for y in 0..rows {
                    std::ptr::copy_nonoverlapping(src.add(y * src_pitch), dst.add(y * row), bytes);
                }
            } else {
                for y in 0..rows {
                    let s =
                        std::slice::from_raw_parts(src.add(y * src_pitch) as *const u32, bytes / 4);
                    let d = std::slice::from_raw_parts_mut(dst.add(y * row) as *mut u32, bytes / 4);
                    for (s, d) in s.iter().zip(d.iter_mut()) {
                        // BGRA -> RGBA: swap the outer two bytes, keep G and A.
                        *d = (s & 0xFF00_FF00) | ((s >> 16) & 0xFF) | ((s & 0xFF) << 16);
                    }
                }
            }
        }
    }
}

/// Creates a BGRA texture: a render target for the video processor, or a
/// staging texture the CPU can map.
unsafe fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    staging: bool,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging {
            0
        } else {
            D3D11_BIND_RENDER_TARGET.0 as u32
        },
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        MiscFlags: 0,
    };
    let mut out: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&desc, None, Some(&mut out))
        .map_err(|e| anyhow!("CreateTexture2D failed: {e}"))?;
    out.ok_or_else(|| anyhow!("CreateTexture2D returned null"))
}

unsafe fn input_type(
    _device: &ID3D11Device,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType> {
    let media = MFCreateMediaType().map_err(|e| anyhow!("MFCreateMediaType failed: {e}"))?;
    media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    media.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    media.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
    media.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
    media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    // The host's encoder sends no B-frames and no reordering, so a decoder is
    // free to hand a picture back as soon as it has the slice.
    let _ = media.SetUINT32(&MF_LOW_LATENCY, 1);
    Ok(media)
}

/// Picks the NV12 output type (the only one a GPU decoder can write into a
/// DXGI surface) and reports the visible size it advertises.
unsafe fn pick_nv12_output(transform: &IMFTransform) -> Result<(IMFMediaType, (u32, u32))> {
    let mut seen = Vec::new();
    for index in 0..32 {
        let Ok(kind) = transform.GetOutputAvailableType(0, index) else {
            break;
        };
        let subtype = kind.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
        if subtype == MFVideoFormat_NV12 {
            let packed = kind.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let mut w = (packed >> 32) as u32;
            let mut h = packed as u32;
            // The frame size is the *coded* size: 1080 comes back as 1088
            // because H.264 works in macroblocks. The display aperture says how
            // much of that is real picture, and without cropping to it the
            // bottom rows of every 1080p stream would be whatever the decoder
            // left there.
            let mut blob = [0u8; std::mem::size_of::<MFVideoArea>()];
            if kind
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, None)
                .is_ok()
            {
                let area: MFVideoArea = std::mem::transmute(blob);
                let right = area.OffsetX.value.saturating_add(area.Area.cx as i16) as u32;
                let bottom = area.OffsetY.value.saturating_add(area.Area.cy as i16) as u32;
                if right > 0 && right <= w {
                    w = right;
                }
                if bottom > 0 && bottom <= h {
                    h = bottom;
                }
            }
            let stride = kind
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|s| s as i32)
                .unwrap_or(0);
            log::debug!("硬件解码输出 NV12 可见 {w}x{h}（coded {}x{}）stride {stride}",
                (packed >> 32) as u32, packed as u32);
            return Ok((kind, (w, h)));
        }
        seen.push(format!("{subtype:?}"));
    }
    bail!("硬件解码器不支持 NV12 输出（可用：{}）", seen.join(", "))
}

/// Hardware H.264 decoders registered on this machine.
///
/// `MFT_ENUM_FLAG_HARDWARE` finds vendor MFTs only, and on Windows that list is
/// often empty: NVIDIA and AMD do not register a decoder MFT at all — hardware
/// H.264 decode happens inside the stock Microsoft decoder, which reaches the
/// GPU through the D3D manager we hand it. So this asks for hardware first and
/// then for everything, and lets the first frame decide: a decoder that hands
/// back a system-memory sample is not a hardware decoder, and `pull` says so.
unsafe fn hardware_decoders() -> Result<Vec<IMFActivate>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut out = Vec::new();
    for flags in [
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
    ] {
        let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            None,
            &mut raw,
            &mut count,
        )
        .map_err(|e| anyhow!("MFTEnumEx failed: {e}"))?;
        if raw.is_null() || count == 0 {
            continue;
        }
        for i in 0..count as usize {
            let slot = &*raw.add(i);
            if let Some(activate) = slot.clone() {
                out.push(activate);
            }
        }
        CoTaskMemFree(Some(raw as *const _));
        if !out.is_empty() {
            break;
        }
    }
    if out.is_empty() {
        bail!("系统里没有 H.264 解码器");
    }
    Ok(out)
}

unsafe fn friendly_name(activates: &IMFActivate) -> Option<String> {
    let attrs: IMFAttributes = activates.cast().ok()?;
    let mut pw = PWSTR::null();
    let mut len = 0u32;
    attrs
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
        .ok()?;
    let name = pw.to_string().ok();
    CoTaskMemFree(Some(pw.as_ptr().cast()));
    name
}

unsafe fn set_bool(codec: &ICodecAPI, key: &GUID, value: bool) -> Result<()> {
    let mut var: VARIANT = std::mem::zeroed();
    let inner = VARIANT_0_0 {
        vt: VT_BOOL,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 {
            boolVal: VARIANT_BOOL(if value { -1 } else { 0 }),
        },
    };
    var.Anonymous = VARIANT_0 {
        Anonymous: ManuallyDrop::new(inner),
    };
    codec.SetValue(key, &var).map_err(anyhow::Error::from)
}

/// Same, for the properties the H.264 decoder declares as `VT_UI4`.
unsafe fn set_ui32(codec: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    let mut var: VARIANT = std::mem::zeroed();
    let inner = VARIANT_0_0 {
        vt: VT_UI4,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { ulVal: value },
    };
    var.Anonymous = VARIANT_0 {
        Anonymous: ManuallyDrop::new(inner),
    };
    codec.SetValue(key, &var).map_err(anyhow::Error::from)
}

/// Packs two halves the way Media Foundation attributes want them: the first
/// value goes in the high dword. `MF_MT_FRAME_SIZE` is (width, height) and
/// `MF_MT_FRAME_RATE` is (numerator, denominator).
fn pack(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

fn texture_of(sample: &IMFSample) -> Result<Option<(ID3D11Texture2D, u32)>> {
    unsafe {
        let buffer = sample
            .GetBufferByIndex(0)
            .map_err(|e| anyhow!("GetBufferByIndex failed: {e}"))?;
        let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() else {
            // Not a GPU sample: the decoder silently fell back to system
            // memory, which our readback path cannot take.
            return Ok(None);
        };
        let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
        dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
            .map_err(|e| anyhow!("IMFDXGIBuffer::GetResource failed: {e}"))?;
        if raw.is_null() {
            return Ok(None);
        }
        let texture = ID3D11Texture2D::from_raw(raw);
        let subresource = dxgi.GetSubresourceIndex().unwrap_or(0);
        Ok(Some((texture, subresource)))
    }
}

/// COM has to be initialised on this thread before any MF object exists, and
/// MFStartup once per process.
fn ensure_mf() -> Result<()> {
    use std::sync::Once;
    static START: Once = Once::new();
    static mut START_ERR: Option<String> = None;
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        // RPC_E_CHANGED_MODE means somebody already initialised this thread as
        // an STA; that is fine for a decoder, just keep going.
        if hr.is_err() && hr.0 != 0x8001_0106u32 as i32 {
            log::debug!("CoInitializeEx: {hr:?}");
        }
        START.call_once(|| {
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                START_ERR = Some(format!("MFStartup failed: {e}"));
            }
        });
        match &*(&raw const START_ERR) {
            Some(e) => bail!("{e}"),
            None => Ok(()),
        }
    }
}

/// Self-check used by `--hwdec-test`.
pub fn selftest(width: usize, height: usize, frames: usize) -> Result<String> {
    use openh264::decoder::Decoder;
    use openh264::encoder::Encoder;
    use openh264::formats::{RGB8Source, YUVBuffer};
    use std::time::Instant;

    struct Rgb {
        w: usize,
        h: usize,
        data: Vec<u8>,
    }
    impl RGB8Source for Rgb {
        fn dimensions_padded(&self) -> (usize, usize) {
            (self.w, self.h)
        }
        fn rgb8_data(&self) -> &[u8] {
            &self.data
        }
    }
    impl openh264::formats::RGBSource for Rgb {
        fn dimensions(&self) -> (usize, usize) {
            (self.w, self.h)
        }
        fn pixel_f32(&self, x: usize, y: usize) -> (f32, f32, f32) {
            let i = (y * self.w + x) * 3;
            (
                self.data[i] as f32,
                self.data[i + 1] as f32,
                self.data[i + 2] as f32,
            )
        }
    }

    // A picture whose two halves are unmistakable: red left, green right, with
    // a white block that moves every frame so the decoder cannot cheat by
    // repeating a reference.
    let make = |shift: usize| -> Rgb {
        let mut data = vec![0u8; width * height * 3];
        for y in 0..height {
            for x in 0..width {
                let i = (y * width + x) * 3;
                let (r, g, b) = if x < width / 2 { (220, 20, 20) } else { (20, 200, 20) };
                let inside = (shift..shift + 32).contains(&x) && (height / 2..height / 2 + 32).contains(&y);
                let (r, g, b) = if inside { (245, 245, 245) } else { (r, g, b) };
                data[i] = r;
                data[i + 1] = g;
                data[i + 2] = b;
            }
        }
        Rgb { w: width, h: height, data }
    };

    let mut encoder = Encoder::new().map_err(|e| anyhow!("OpenH264 encoder: {e}"))?;
    let mut stream = Vec::new();
    for frame in 0..frames.max(4) {
        let rgb = make((frame * 24) % width.max(48));
        let yuv = YUVBuffer::from_rgb8_source(rgb);
        let bitstream = encoder.encode(&yuv).map_err(|e| anyhow!("encode: {e}"))?;
        bitstream.write_vec(&mut stream);
    }
    if stream.is_empty() {
        bail!("编码器没有产出码流");
    }
    let units = split_access_units(&stream);
    log::debug!("码流 {} 字节，{} 个访问单元", stream.len(), units.len());

    // ---- hardware ----
    let mut decoder = HwDecoder::open(width as u32, height as u32, 30)?;
    let mut hw_ms = Vec::new();
    let mut decoded = 0;
    let mut sample = String::new();
    for (n, unit) in units.iter().enumerate() {
        let started = Instant::now();
        let got = decoder.decode(unit)?;
        // Skip the first two: texture and view creation happen inside them.
        if n >= 2 {
            hw_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        if let Some(frame) = got {
            decoded += 1;
            // Left half red, right half green: proves both the decode and the
            // colour conversion landed the right way round.
            let at = |x: usize, y: usize| frame.pixels[y * frame.width + x];
            let left = at(frame.width / 4, frame.height / 2);
            let right = at(frame.width * 3 / 4, frame.height / 4);
            sample = format!(
                "{}x{} 左({},{},{}) 右({},{},{})",
                frame.width, frame.height, left.r(), left.g(), left.b(), right.r(), right.g(), right.b()
            );
            if decoded == 1 {
                anyhow::ensure!(
                    left.r() > 150 && left.b() < 90,
                    "左半应该是红色，实际 RGB({},{},{})",
                    left.r(), left.g(), left.b()
                );
                anyhow::ensure!(
                    right.g() > 140 && right.r() < 90,
                    "右半应该是绿色，实际 RGB({},{},{})",
                    right.r(), right.g(), right.b()
                );
            }
        }
    }
    anyhow::ensure!(decoded > 0, "硬件解码器没有解出任何画面");

    // ---- software, for comparison ----
    let mut soft = Decoder::new().map_err(|e| anyhow!("OpenH264 decoder: {e}"))?;
    let mut soft_ms = Vec::new();
    for (n, unit) in units.iter().enumerate() {
        let started = Instant::now();
        if let Ok(Some(yuv)) = soft.decode(unit) {
            // Include the RGBA conversion: that work is inside the hardware
            // path's readback too, so leaving it out would flatter OpenH264.
            let (w, h) = openh264::formats::YUVSource::dimensions(&yuv);
            let mut rgba = vec![0u8; w * h * 4];
            yuv.write_rgba8(&mut rgba);
        }
        if n >= 2 {
            soft_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
    }

    let mean = |v: &[f64]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    Ok(format!(
        "{} | 硬件 {:.2} ms/帧 | 软件 {:.2} ms/帧 | {} 帧 | {sample}",
        decoder.name(),
        mean(&hw_ms),
        mean(&soft_ms),
        decoded
    ))
}

/// Cuts an Annex-B stream into access units: one whole picture per slice, with
/// the parameter sets that precede it attached.
///
/// A hardware decoder expects a complete picture per `ProcessInput`, not one
/// NAL at a time — handing it an SPS on its own leaves it waiting for a slice
/// that never arrives in that call. A new unit starts at an AUD, at an SPS that
/// follows a coded slice, or at a slice whose first macroblock is 0 (`first_mb_
/// in_slice` is ue(v), so a zero starts with a 1 bit).
fn split_access_units(data: &[u8]) -> Vec<&[u8]> {
    // (start of NAL including its start code, index of the NAL header byte)
    let mut nals: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            nals.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    let mut begin = match nals.first() {
        Some((start, _)) => *start,
        None => return out,
    };
    let mut has_slice = false;
    for (index, (start, payload)) in nals.iter().enumerate() {
        if index > 0 {
            let kind = data[*payload] & 0x1F;
            let first_bit = data.get(payload + 1).map(|b| b & 0x80 != 0).unwrap_or(false);
            let new_unit = (kind == 9)
                || (kind == 7 && has_slice)
                || ((kind == 1 || kind == 5) && has_slice && first_bit);
            if new_unit {
                out.push(&data[begin..*start]);
                begin = *start;
                has_slice = false;
            }
        }
        let kind = data[*payload] & 0x1F;
        if kind == 1 || kind == 5 {
            has_slice = true;
        }
    }
    out.push(&data[begin..]);
    out
}

#[cfg(test)]
mod tests {
    use super::split_access_units;

    /// 一个 NAL 单元：起始码 + 头部字节（类型在低 5 位）+ 一个负载字节。
    fn nal(kind: u8, first_byte: u8) -> Vec<u8> {
        vec![0, 0, 0, 1, kind, first_byte]
    }

    /// 参数集必须跟着它后面那张图一起交出去，否则解码器会等一个永远不来
    /// 的切片；而两个切片之间又必须切开，否则第二帧被当成第一帧的续片。
    #[test]
    fn access_units_keep_parameter_sets_with_their_slice() {
        let mut stream = Vec::new();
        stream.extend(nal(0x67, 0x42)); // SPS
        stream.extend(nal(0x68, 0xCE)); // PPS
        stream.extend(nal(0x65, 0x88)); // IDR 切片，first_mb_in_slice=0
        stream.extend(nal(0x41, 0x9A)); // 普通切片，first_mb_in_slice=0
        let units = split_access_units(&stream);
        assert_eq!(units.len(), 2, "两帧应该切成两个访问单元");
        assert_eq!(units[0].len(), 18, "SPS+PPS+IDR 属于同一帧");
        assert_eq!(units[1][4], 0x41);
    }

    /// `first_mb_in_slice` 不是 0 的切片是同一帧的后半段（多切片编码），
    /// 不能切出去。
    #[test]
    fn continuation_slices_stay_in_the_same_unit() {
        let mut stream = Vec::new();
        stream.extend(nal(0x67, 0x42));
        stream.extend(nal(0x65, 0x88)); // 第一片
        stream.extend(nal(0x65, 0x11)); // 续片：首比特为 0
        let units = split_access_units(&stream);
        assert_eq!(units.len(), 1);
    }

    #[test]
    fn empty_and_garbage_input_yields_nothing() {
        assert!(split_access_units(&[]).is_empty());
        assert!(split_access_units(&[1, 2, 3]).is_empty());
    }
}
