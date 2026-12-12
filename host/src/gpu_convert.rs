//! GPU-side BGRA → NV12 conversion through `ID3D11VideoProcessor`.
//!
//! The CPU version of this conversion measured **7.06 ms/frame at 1080p** and
//! **14.12 ms at 2560x1600** (`--nv12-bench`) — most of a 16.7 ms 60 fps budget
//! spent on a memcpy-shaped task, serialised in front of every NVENC call.
//!
//! This module does the same work on the video processor (~0.2 ms) and writes
//! straight into the texture NVENC encodes from, so the converted frame never
//! travels back to the CPU. Compared with a CPU conversion followed by an NV12
//! upload, it also removes the per-frame `Map` stall from the encode thread.

#![cfg(windows)]

use anyhow::{anyhow, Result};
use std::cell::RefCell;
use windows::core::Interface;
use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CAPS,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

/// Create a plain shader/render-target texture — the shape both the video
/// processor views and an NVENC registered resource need.
pub(crate) fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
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
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| anyhow!("CreateTexture2D({width}x{height}) failed: {e}"))?;
    }
    texture.ok_or_else(|| anyhow!("CreateTexture2D returned no texture"))
}

/// One uploaded cursor bitmap plus the input view built for it.
///
/// `serial` is the shape's version: an unchanged cursor reuses the texture and
/// its view, a new one overwrites the pixels in place when the size still
/// matches (an animated cursor usually does), and only a size change pays for
/// a new texture.
struct CursorTexture {
    serial: u64,
    width: u32,
    height: u32,
    /// Held so `view` stays valid.
    _texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorInputView,
}

/// A BGRA→NV12 converter bound to one output texture.
///
/// All the expensive setup (enumerator, processor, views) happens once per
/// encoder session; the per-frame path is one `VideoProcessorBlt` — plus the
/// same call again with a second stream when the pointer arrow has to be
/// composited, which is why the capture texture can stay in VRAM.
pub(crate) struct GpuConverter {
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    video_device: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// Texture the CPU upload path writes into (`convert`).
    input_texture: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    /// Input views for textures that come from the capture ring. A view binds
    /// one resource, so each ring slot needs its own; they are cached by
    /// texture and the texture is kept alive alongside, which also rules out a
    /// pointer being reused for a different resource.
    ring_views: RefCell<Vec<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>>,
    /// Input view for the current cursor bitmap, rebuilt (or re-uploaded) only
    /// when the desktop's cursor changes. The pointer shape is an arbitrary
    /// bitmap: a 32 px arrow, a 64 px themed set, a 48 px I-beam.
    cursor_tex: RefCell<Option<CursorTexture>>,
    /// The view description every cursor texture is created with.
    cursor_desc: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    /// Set when the driver reports it can alpha-blend a second input stream.
    /// Without it the arrow cannot be composited on the GPU, and the caller
    /// must stay on the CPU path.
    cursor_supported: bool,
    /// One-shot readback used to confirm the arrow really landed in the output.
    verify_staging: RefCell<Option<ID3D11Texture2D>>,
    width: u32,
    height: u32,
}

impl GpuConverter {
    /// Build a converter that writes its NV12 output into `output`, which is
    /// normally the texture already registered with NVENC.
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        output: &ID3D11Texture2D,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let width = width & !1;
        let height = height & !1;
        if width == 0 || height == 0 {
            return Err(anyhow!("GPU conversion needs a non-zero even size"));
        }

        unsafe {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .map_err(|e| anyhow!("ID3D11VideoDevice not available: {e}"))?;
            let video_context: ID3D11VideoContext = context
                .cast()
                .map_err(|e| anyhow!("ID3D11VideoContext not available: {e}"))?;

            let rate = DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: rate,
                OutputWidth: width,
                OutputHeight: height,
                // Speed over quality: this runs once per captured frame on the
                // critical path, and the CPU path it replaces was pure cost.
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(|e| anyhow!("CreateVideoProcessorEnumerator failed: {e}"))?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| anyhow!("CreateVideoProcessor failed: {e}"))?;

            let input_texture =
                create_texture(device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM)?;

            let mut in_desc: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC = std::mem::zeroed();
            in_desc.FourCC = 0;
            in_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
            in_desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: 0,
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            video_device
                .CreateVideoProcessorInputView(
                    &input_texture,
                    &enumerator,
                    &in_desc,
                    Some(&mut input_view),
                )
                .map_err(|e| anyhow!("CreateVideoProcessorInputView failed: {e}"))?;
            let input_view =
                input_view.ok_or_else(|| anyhow!("CreateVideoProcessorInputView returned null"))?;

            let mut out_desc: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC = std::mem::zeroed();
            out_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
            out_desc.Anonymous.Texture2D = D3D11_TEX2D_VPOV { MipSlice: 0 };
            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            video_device
                .CreateVideoProcessorOutputView(
                    output,
                    &enumerator,
                    &out_desc,
                    Some(&mut output_view),
                )
                .map_err(|e| anyhow!("CreateVideoProcessorOutputView failed: {e}"))?;
            let output_view = output_view
                .ok_or_else(|| anyhow!("CreateVideoProcessorOutputView returned null"))?;

            // Input is full-range BGRA (the desktop compositor's format output).
            // Output stays limited-range BT.601 so colours match what the CPU
            // converter produced — no visual change for existing clients.
            let full_range_rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let limited_bt601 = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0b10 };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &full_range_rgb);
            video_context.VideoProcessorSetStreamColorSpace(&processor, 1, &full_range_rgb);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &limited_bt601);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                1,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );

            // The pointer rides as a second input stream, scaled 1:1 into a
            // rectangle the size of its own bitmap. Whether that is possible at
            // all is a driver capability, so ask rather than find out per frame.
            let mut caps: D3D11_VIDEO_PROCESSOR_CAPS = std::mem::zeroed();
            enumerator
                .GetVideoProcessorCaps(&mut caps)
                .map_err(|e| anyhow!("GetVideoProcessorCaps failed: {e}"))?;
            let cursor_supported = caps.MaxInputStreams >= 2
                && caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM.0 as u32 != 0;

            // Planar alpha 1.0 = take the surface's own alpha as-is.
            video_context.VideoProcessorSetStreamAlpha(&processor, 1, true, 1.0);
            video_context.VideoProcessorSetStreamDestRect(&processor, 1, false, None);

            Ok(Self {
                context: context.clone(),
                video_context,
                video_device: video_device.clone(),
                enumerator,
                processor,
                input_texture,
                input_view,
                output: output.clone(),
                output_view,
                ring_views: RefCell::new(Vec::new()),
                // The cursor texture is created on the first shape that has to
                // be composited: until the desktop reports one there is nothing
                // to upload, and a session may never need it at all.
                cursor_tex: RefCell::new(None),
                cursor_desc: in_desc,
                cursor_supported,
                verify_staging: RefCell::new(None),
                width,
                height,
            })
        }
    }

    /// True when the pointer arrow can be composited on the GPU for a frame
    /// taken straight from capture. False means the caller has to keep the CPU
    /// path (which bakes the arrow into the pixels itself) for such frames.
    pub(crate) fn cursor_supported(&self) -> bool {
        self.cursor_supported
    }

    /// Convert one captured BGRA texture into the bound output texture and
    /// composite the pointer at `cursor` when one is wanted — a single extra
    /// input stream in the very same `VideoProcessorBlt`. The picture never
    /// leaves VRAM, and the cursor bitmap is only re-uploaded when it changes.
    pub(crate) fn convert_texture(
        &self,
        texture: &ID3D11Texture2D,
        cursor: Option<&crate::backend::PointerDraw>,
    ) -> Result<()> {
        anyhow::ensure!(
            cursor.is_none() || self.cursor_supported,
            "no GPU stream available for the pointer"
        );
        unsafe {
            let source = self.input_view_for(texture)?;
            let mut streams: Vec<D3D11_VIDEO_PROCESSOR_STREAM> = Vec::with_capacity(2);
            let mut main: D3D11_VIDEO_PROCESSOR_STREAM = std::mem::zeroed();
            main.Enable = TRUE;
            main.OutputIndex = 0;
            main.InputFrameOrField = 0;
            main.pInputSurface = std::mem::ManuallyDrop::new(Some(source));
            streams.push(main);

            if let Some(pointer) = cursor {
                let view = self.cursor_view_for(pointer)?;
                let rect = self.cursor_rect(pointer);
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.processor, 1, true, Some(&rect));
                let mut overlay: D3D11_VIDEO_PROCESSOR_STREAM = std::mem::zeroed();
                overlay.Enable = TRUE;
                overlay.OutputIndex = 0;
                overlay.InputFrameOrField = 0;
                overlay.pInputSurface = std::mem::ManuallyDrop::new(Some(view));
                streams.push(overlay);
            } else {
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.processor, 1, false, None);
            }

            self.video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams)
                .map_err(|e| anyhow!("VideoProcessorBlt failed: {e}"))?;
        }
        Ok(())
    }

    /// Where the pointer bitmap lands in the picture: its hotspot at the
    /// pointer position, kept inside the frame.
    ///
    /// The whole bitmap is nudged rather than clipped — a half-drawn I-beam at
    /// the very edge would look worse than one that stops a pixel or two short,
    /// and the hotspot stays visible either way.
    fn cursor_rect(&self, pointer: &crate::backend::PointerDraw) -> RECT {
        let (w, h) = (pointer.sprite.width as i32, pointer.sprite.height as i32);
        let left = (pointer.x - pointer.sprite.hot_x as i32).clamp(0, (self.width as i32 - w).max(0));
        let top = (pointer.y - pointer.sprite.hot_y as i32).clamp(0, (self.height as i32 - h).max(0));
        RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    /// The input view for `pointer`'s bitmap, uploading it first if this is a
    /// shape the converter has not seen yet.
    fn cursor_view_for(
        &self,
        pointer: &crate::backend::PointerDraw,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let sprite = &pointer.sprite;
        let mut slot = self.cursor_tex.borrow_mut();
        if let Some(current) = slot.as_mut() {
            if current.serial == sprite.serial
                && current.width == sprite.width
                && current.height == sprite.height
            {
                return Ok(current.view.clone());
            }
            if current.width == sprite.width && current.height == sprite.height {
                // Animated cursor: same box, new frame. Reusing the texture
                // keeps this to one small upload.
                unsafe {
                    self.context.UpdateSubresource(
                        &current._texture,
                        0,
                        None,
                        sprite.bgra.as_ptr() as *const _,
                        sprite.width * 4,
                        0,
                    );
                }
                current.serial = sprite.serial;
                return Ok(current.view.clone());
            }
        }
        let texture = create_texture(
            &self.device()?,
            sprite.width,
            sprite.height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )?;
        unsafe {
            self.context.UpdateSubresource(
                &texture,
                0,
                None,
                sprite.bgra.as_ptr() as *const _,
                sprite.width * 4,
                0,
            );
        }
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(&texture, &self.enumerator, &self.cursor_desc, Some(&mut view))
                .map_err(|e| anyhow!("CreateVideoProcessorInputView(pointer) failed: {e}"))?;
        }
        let view = view.ok_or_else(|| anyhow!("CreateVideoProcessorInputView(pointer) returned null"))?;
        *slot = Some(CursorTexture {
            serial: sprite.serial,
            width: sprite.width,
            height: sprite.height,
            _texture: texture,
            view: view.clone(),
        });
        Ok(view)
    }

    /// The device the output texture belongs to — the same one everything else
    /// here was created on.
    fn device(&self) -> Result<ID3D11Device> {
        Ok(unsafe { self.output.GetDevice()? })
    }

    /// Input view for a capture texture, created once per texture. The texture
    /// is kept in the cache so its address cannot be handed to a different
    /// resource while the view still points at it.
    unsafe fn input_view_for(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let key = texture.as_raw() as usize;
        {
            let cache = self.ring_views.borrow();
            if let Some((_, _, view)) = cache.iter().find(|(k, _, _)| *k == key) {
                return Ok(view.clone());
            }
        }
        let mut desc: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC = std::mem::zeroed();
        desc.FourCC = 0;
        desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        desc.Anonymous.Texture2D = D3D11_TEX2D_VPIV {
            MipSlice: 0,
            ArraySlice: 0,
        };
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        self.video_device
            .CreateVideoProcessorInputView(texture, &self.enumerator, &desc, Some(&mut view))
            .map_err(|e| anyhow!("CreateVideoProcessorInputView(capture) failed: {e}"))?;
        let view = view.ok_or_else(|| anyhow!("CreateVideoProcessorInputView(capture) returned null"))?;
        let mut cache = self.ring_views.borrow_mut();
        // A lost display recreates the ring; drop stale views rather than
        // letting a long session accumulate them.
        if cache.len() >= 12 {
            cache.clear();
        }
        cache.push((key, texture.clone(), view.clone()));
        Ok(view)
    }

    /// One-shot check that the pointer really landed in the encoded picture.
    ///
    /// The driver advertising `ALPHA_STREAM` and the pointer actually being
    /// composited are two different claims, and a silently missing cursor is
    /// invisible in the logs. This reads the sprite's brightest opaque pixel
    /// back once: nothing on the desktop is guaranteed to be white there, so a
    /// bright, colourless pixel means the pointer was drawn. It costs one 3 MB
    /// copy per session, and a sprite with no bright pixel is simply skipped.
    pub(crate) fn verify_cursor(&self, pointer: &crate::backend::PointerDraw) -> Result<()> {
        let Some((sx, sy)) = brightest_pixel(&pointer.sprite) else {
            return Ok(());
        };
        let rect = self.cursor_rect(pointer);
        unsafe {
            anyhow::ensure!(
                self.width >= pointer.sprite.width && self.height >= pointer.sprite.height,
                "frame is smaller than the pointer bitmap"
            );
            let mut staging = self.verify_staging.borrow_mut();
            if staging.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                // The device is reachable through the output texture's parent.
                let device: ID3D11Device = self.output.GetDevice()?;
                device.CreateTexture2D(&desc, None, Some(&mut tex))?;
                *staging = tex;
            }
            let staging = staging.as_ref().ok_or_else(|| anyhow!("no staging texture"))?;
            self.context.CopyResource(staging, &self.output);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            // The brightest opaque pixel of the sprite itself, moved into the
            // picture: if the pointer was composited, that pixel is bright there
            // unless the desktop under it happened to be brighter still.
            let (px, py) = ((rect.left + sx as i32) as usize, (rect.top + sy as i32) as usize);
            let y_plane = std::slice::from_raw_parts(
                mapped.pData as *const u8,
                mapped.RowPitch as usize * self.height as usize,
            );
            let uv = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(mapped.RowPitch as usize * self.height as usize),
                mapped.RowPitch as usize * (self.height as usize / 2),
            );
            let luma = y_plane[py * mapped.RowPitch as usize + px];
            let uv_row = py / 2;
            let u = uv[uv_row * mapped.RowPitch as usize + (px & !1)];
            let v = uv[uv_row * mapped.RowPitch as usize + (px & !1) + 1];
            self.context.Unmap(staging, 0);
            anyhow::ensure!(
                luma >= 200 && u.abs_diff(128) < 24 && v.abs_diff(128) < 24,
                "the pointer did not reach the picture (Y={luma} U={u} V={v})"
            );
        }
        Ok(())
    }

    /// Convert one tightly packed BGRA frame into the bound output texture.
    pub(crate) fn convert(&self, bgra: &[u8]) -> Result<()> {
        let pitch = self.width * 4;
        let needed = pitch as usize * self.height as usize;
        anyhow::ensure!(
            bgra.len() >= needed,
            "BGRA buffer too small for {}x{}: {} bytes, need {}",
            self.width,
            self.height,
            bgra.len(),
            needed
        );

        unsafe {
            // Default-usage texture, so this is a plain driver-side upload; it
            // replaces the CPU conversion loop, not adds to it.
            self.context.UpdateSubresource(
                &self.input_texture,
                0,
                None,
                bgra.as_ptr() as *const core::ffi::c_void,
                pitch,
                0,
            );

            let mut stream: D3D11_VIDEO_PROCESSOR_STREAM = std::mem::zeroed();
            stream.Enable = TRUE;
            stream.OutputIndex = 0;
            stream.InputFrameOrField = 0;
            stream.pInputSurface =
                std::mem::ManuallyDrop::new(Some(self.input_view.clone()));

            self.video_context
                .VideoProcessorBlt(
                    &self.processor,
                    &self.output_view,
                    0,
                    std::slice::from_ref(&stream),
                )
                .map_err(|e| anyhow!("VideoProcessorBlt failed: {e}"))?;
        }

        Ok(())
    }
}

/// Dev diagnostic (`--gpu-convert-test`): does this driver actually composite
/// the pointer arrow as a second video-processor stream, and does it honour the
/// arrow's transparent pixels?
///
/// Everything here is synthetic, so it needs no desktop and no NVENC: a solid
/// blue source texture goes in, and two pixels come back out. The arrow's white
/// fill has to be white, and a `.` pixel next to it has to still be blue. If the
/// driver drops the second stream the first check fails; if it ignores per-pixel
/// alpha the second one does.
pub fn selftest() -> Result<String> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            windows::Win32::Graphics::Direct3D11::D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
        let context = context.ok_or_else(|| anyhow!("no D3D11 context"))?;

        let (w, h) = (640u32, 360u32);
        let output = create_texture(&device, w, h, DXGI_FORMAT_NV12)?;
        let converter = GpuConverter::new(&device, &context, &output, w, h, 60)?;
        if !converter.cursor_supported() {
            return Ok("driver reports no ALPHA_STREAM / <2 input streams: the arrow \
                       has to stay on the CPU path here"
                .to_string());
        }

        let source = create_texture(&device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        // Solid blue, BGRA. Any pixel the arrow leaves alone must come back blue.
        let bgra = [255u8, 0, 0, 255].repeat((w * h) as usize);
        context.UpdateSubresource(
            &source,
            0,
            None,
            bgra.as_ptr() as *const core::ffi::c_void,
            w * 4,
            0,
        );

        let at = (100, 100);
        let pointer = crate::backend::PointerDraw {
            x: at.0,
            y: at.1,
            sprite: std::sync::Arc::new(crate::backend::CursorSprite::arrow()),
        };
        converter.convert_texture(&source, Some(&pointer))?;

        // Read the NV12 result back.
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
        let staging = staging.ok_or_else(|| anyhow!("no staging texture"))?;
        context.CopyResource(&staging, &output);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let luma = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize);
        let chroma = std::slice::from_raw_parts(
            (mapped.pData as *const u8).add(pitch * h as usize),
            pitch * (h as usize / 2),
        );
        let sample = |x: i32, y: i32| -> (u8, u8, u8) {
            let (px, py) = (x as usize, y as usize);
            let uv = py / 2 * pitch + (px & !1);
            (
                luma[py * pitch + px],
                chroma[uv],
                chroma[uv + 1],
            )
        };
        // Centre of the arrow's white fill (row 8, column 6 of the shape).
        let fill = sample(at.0 + 6, at.1 + 8);
        // A `.` pixel right of the widest row: must stay the source colour.
        let clear = sample(at.0 + 12, at.1 + 0);
        context.Unmap(&staging, 0);

        // BT.601 limited range of pure blue is about (41, 240, 110).
        let blue = |p: (u8, u8, u8)| {
            p.0.abs_diff(41) < 24 && p.1.abs_diff(240) < 32 && p.2.abs_diff(110) < 32
        };
        let white = |p: (u8, u8, u8)| {
            p.0 >= 200 && p.1.abs_diff(128) < 24 && p.2.abs_diff(128) < 24
        };
        if !white(fill) {
            return Err(anyhow!(
                "the arrow was not composited: fill pixel is Y={} U={} V={}",
                fill.0,
                fill.1,
                fill.2
            ));
        }
        if !blue(clear) {
            return Err(anyhow!(
                "the arrow's transparent pixels were painted over: Y={} U={} V={} \
                 (expected the source blue)",
                clear.0,
                clear.1,
                clear.2
            ));
        }

        // Finally the real thing: the same texture going straight into NVENC,
        // arrow and all. This is the path a live stream takes; if it works here
        // the only untested part left is DXGI handing over the surface.
        let shared = std::sync::Arc::new(crate::backend::GpuDevice {
            device: device.clone(),
            context: context.clone(),
        });
        let need_pixels = std::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
        let frame = crate::backend::Frame {
            width: w,
            height: h,
            bgra: Vec::new(),
            gpu: Some(crate::backend::GpuFrame {
                texture: source.clone(),
                device: shared.clone(),
                need_pixels: need_pixels.clone(),
                cursor: Some(pointer.clone()),
                width: w,
                height: h,
            }),
        };
        let mut enc = crate::encoder::VideoEncoder::new(
            w,
            h,
            60,
            4_000_000,
            &[crate::hw_encoder::Codec::H264],
            Some(shared),
        )?;
        let started = std::time::Instant::now();
        let data = enc.encode(&frame, true)?;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        if data.is_empty() {
            return Err(anyhow!(
                "the encoder produced nothing from the texture (it fell back: need_pixels={})",
                need_pixels.load(core::sync::atomic::Ordering::Relaxed)
            ));
        }

        Ok(format!(
            "arrow composited, transparency kept (fill Y={} U={} V={}, clear Y={} U={} V={}); \
             encoded {} bytes from the texture with {} in {:.2} ms",
            fill.0,
            fill.1,
            fill.2,
            clear.0,
            clear.1,
            clear.2,
            data.len(),
            enc.encoder_name(),
            elapsed
        ))
    }
}

/// The brightest fully opaque pixel of a sprite, as an offset from its corner.
///
/// Used by the one-shot compositing check: a pixel that is both opaque and
/// bright is the one thing a captured frame is unlikely to contain by accident.
/// `None` when the sprite has no such pixel (a dark or translucent cursor), in
/// which case the check is skipped instead of failing.
fn brightest_pixel(sprite: &crate::backend::CursorSprite) -> Option<(u32, u32)> {
    let mut best: Option<(u32, u32, u32)> = None;
    for y in 0..sprite.height {
        for x in 0..sprite.width {
            let i = ((y * sprite.width + x) * 4) as usize;
            let p = &sprite.bgra[i..i + 4];
            if p[3] != 255 {
                continue;
            }
            let luma = (p[2] as u32 * 299 + p[1] as u32 * 587 + p[0] as u32 * 114) / 1000;
            if best.map_or(true, |(_, _, b)| luma > b) {
                best = Some((x, y, luma));
            }
        }
    }
    best.filter(|(_, _, luma)| *luma >= 200)
        .map(|(x, y, _)| (x, y))
}
