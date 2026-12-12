//! Windows Media Foundation hardware H.264 encoder.
//!
//! Enumerates *every* GPU vendor's hardware H.264 MFT (NVIDIA / Intel / AMD)
//! via `MFTEnumEx`, feeds it NV12 converted on the CPU (cheap compared to a
//! full software encode) and drives the MFT through its event loop (async
//! MFTs) or directly (synchronous ones).
//!
//! Laptops are the reason this tries all of them: an Optimus machine exposes
//! both an Intel and an NVIDIA encoder, and the Intel one rejects plenty of
//! desktop resolutions (it wants 16-aligned sizes). Stopping at the first
//! encoder that merely *activates* leaves those machines on software.
//! Any failure here is fine: `encoder.rs` falls back to the software encoder.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncAdaptiveMode, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncCommonRealTime, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxQP,
    CODECAPI_AVEncVideoMaxNumRefFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFAttributes, IMFMediaEvent, IMFMediaEventGenerator, IMFSample,
    IMFTransform, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_EVENT_FLAG_NO_WAIT, MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_SUBTYPE, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_INFO,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFSTARTUP_LITE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_LOW_LATENCY, MF_VERSION, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_H265, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFSampleExtension_CleanPoint,
    METransformHaveOutput, METransformNeedInput, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
    MF_E_TRANSFORM_STREAM_CHANGE,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
    MFMediaType_Video, MFStartup, MFTEnumEx, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL,
    eAVEncCommonRateControlMode_CBR, eAVEncAdaptiveMode_None, eAVEncH264VProfile_Main,
};
use windows::Win32::Media::timeBeginPeriod;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_I4,
};

use crate::backend::Frame;

/// Which codec a hardware MFT actually ended up encoding as. Drives the
/// NAL-type knowledge elsewhere (SPS/PPS re-attach, keyframe scan): H.264
/// NAL types and H.265 NAL types differ, and AV1 uses OBUs, not NALs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    H265,
    Av1,
}

impl Codec {
    /// The wire byte the server hello carries for this codec.
    pub fn wire(self) -> u8 {
        match self {
            Codec::H264 => crate::protocol::CODEC_H264,
            Codec::H265 => crate::protocol::CODEC_H265,
            Codec::Av1 => crate::protocol::CODEC_AV1,
        }
    }

    /// The Media Foundation output subtype this codec encodes to.
    fn subtype(self) -> GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::H265 => MFVideoFormat_H265,
            Codec::Av1 => MFVideoFormat_AV1,
        }
    }
}

/// How long to wait for the encoder to hand back a packet before giving up.
const EVENT_TIMEOUT: Duration = Duration::from_secs(1);

/// Why the last `HwEncoder::new` failed, for the GUI ("software encode" alone
/// tells the user nothing about what to fix).
static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub(crate) fn set_last_error(msg: impl Into<String>) {
    if let Ok(mut slot) = LAST_ERROR.lock() {
        *slot = msg.into();
    }
}

/// Human-readable reason the last hardware encoder attempt failed; empty when
/// hardware encode worked.
pub fn last_error() -> String {
    LAST_ERROR.lock().map(|s| s.clone()).unwrap_or_default()
}

/// Events every async MFT sends while we wait for something else.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ev {
    NeedInput,
    HaveOutput,
    Other,
}

pub struct HwEncoder {
    transform: IMFTransform,
    /// The activation object that produced [transform], kept only so `Drop`
    /// can call `ShutdownObject`.
    ///
    /// A GeForce permits exactly one NVENC session, and the MFT does not give
    /// it back when the last interface reference goes away: the activation
    /// object has to be shut down. v0.3.15 and earlier never did, so the first
    /// session that ended unusually (an aborted connection, a thread that
    /// outlived it) left a session behind and *every* later attempt failed
    /// with "SetOutputType (H264): the D3D device does not support this type
    /// (0xC00D6D76)" - measured on this GTX 1060: one encoder alive, the
    /// second one refused. The process stayed on the software encoder for the
    /// rest of its life, 25 ms per frame at 1080x1728, ~21 fps.
    activate: Option<IMFActivate>,
    /// `None` for synchronous MFTs: they have no event generator and are
    /// driven by plain ProcessInput/ProcessOutput calls.
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    width: usize,
    height: usize,
    /// Size the frames really have; `(width, height)` may be larger when the
    /// encoder demanded 16-aligned dimensions and we padded.
    src_width: usize,
    src_height: usize,
    nv12: Vec<u8>,
    /// Presentation timestamp of the next frame, microseconds.
    pts_us: u64,
    step_us: u64,
    /// True when the MFT has signaled that it can take another input sample.
    need_input: bool,
    /// Bytes from outputs that arrived while we were waiting for input.
    pending: Vec<u8>,
    out_info: MFT_OUTPUT_STREAM_INFO,
    fps: u32,
    bitrate_bps: u32,
    /// Cached SPS/PPS (Annex B, with start codes) observed in the output
    /// stream, re-attached to every IDR that lacks them.
    params: Vec<u8>,
    /// Set for exactly one [HwEncoder::encode] call. The input sample then
    /// carries the per-sample "force key frame" attributes, so this frame is
    /// encoded as an IDR instead of waiting for the scheduled GOP boundary.
    ///
    /// This is the *only* safe way to force an IDR on a running MFT: the
    /// attribute is read by the encoder from the sample it is handed, so no
    /// method is called on the live transform. Writing the same GUID through
    /// `ICodecAPI::SetValue` is what wedged the driver (see
    /// `request_keyframe` below) and stays forbidden.
    force_idr: bool,
    /// Latched once per encoder if a forced request came back as a P picture,
    /// i.e. this driver ignores the per-sample attribute. Logged once, then
    /// the caller falls back to the natural GOP - without spamming.
    force_idr_ignored: bool,
    /// Consecutive forced requests that produced no IDR. An async MFT answers
    /// with older packets, so a single miss is normal; three in a row is not.
    force_idr_misses: u32,
    name: String,
    /// The codec this MFT actually encodes as (H.264 / HEVC / AV1). Kept
    /// separate from the `codec` field above, which is the ICodecAPI knob.
    video_codec: Codec,
}

// COM interfaces are used from a single thread; the windows crate types are
// only `!Send` by default, nothing here actually escapes the encoder thread.
unsafe impl Send for HwEncoder {}

/// Alignment some hardware encoders insist on (Intel Quick Sync in practice).
fn align16(v: usize) -> usize {
    (v + 15) & !15
}

/// One entry of the "try these input sizes" list, best first.
fn size_candidates(w: usize, h: usize) -> Vec<(usize, usize)> {
    let base = (align16(w), align16(h));
    if base == (w, h) {
        vec![(w, h)]
    } else {
        vec![(w, h), base]
    }
}

impl HwEncoder {
    /// Build a hardware encoder trying the requested codecs in order.
    /// `want` lists the codecs the client asked for, best first (H.264, then
    /// HEVC, then AV1). H.264 is always first: its MFT emits an IDR as the
    /// very first frame without per-sample force-keyframe, which NVIDIA's
    /// driver ignores on HEVC/AV1 MFTs. On return the encoder's actual codec
    /// is whichever one first produced a working MFT; read it back with
    /// [`Self::codec`].
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32, want: &[Codec]) -> Result<Self> {
        // Dedup while preserving order; H.264 is the floor.
        // H264 先于 HEVC/AV1：NVIDIA 驱动忽略 HEVC/AV1 MFT 的 force-IDR。
        let mut order: Vec<Codec> = want.to_vec();
        for c in [Codec::H264, Codec::H265, Codec::Av1] {
            if !order.contains(&c) {
                order.push(c);
            }
        }
        let mut last = None;
        for attempt in 0..3 {
            match Self::try_new(width, height, fps, bitrate_bps, &order) {
                Ok(enc) => return Ok(enc),
                Err(e) => {
                    // Only the "session budget" refusal is worth waiting for:
                    // it means a previous encoder of ours is still unwinding,
                    // and it releases within a few hundred milliseconds. Any
                    // other failure (no encoder at all, a broken driver) will
                    // answer exactly the same way a second later.
                    let busy = format!("{e:#}").contains("0xC00D6D76");
                    last = Some(e);
                    if !busy || attempt == 2 {
                        break;
                    }
                    log::info!(
                        "hardware encoder is busy (another session is still being released); retrying"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(400));
                }
            }
        }
        Err(last.expect("loop always runs at least once"))
    }

    fn try_new(width: u32, height: u32, fps: u32, bitrate_bps: u32, want: &[Codec]) -> Result<Self> {
        static MF_STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        MF_STARTED.get_or_init(|| unsafe {
            // Without this, Windows timers tick every ~15.6 ms and our
            // 1 ms event-polling naps below really sleep that long — that
            // alone added ~30 ms per frame on a laptop iGPU.
            timeBeginPeriod(1);
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                log::debug!("MFStartup: {e}");
                set_last_error(format!(
                    "Media Foundation could not start ({e}); the media stack is broken on this machine"
                ));
            }
        });

        // H.264 4:2:0 needs even dimensions.
        let width = (width & !1) as usize;
        let height = (height & !1) as usize;
        let fps = fps.max(1);
        let bitrate_bps = bitrate_bps.max(500_000);

        let mut failures: Vec<String> = Vec::new();
        unsafe {
            // Try each requested codec in turn. AV1/HEVC hardware is rare and
            // vendor-specific, so a codec with no registered MFT simply yields
            // to the next one; only the final H.264 failure is fatal.
            for &codec in want {
                let subtype = codec.subtype();
                let mut activators =
                    match enum_encoders_for(subtype, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)
                    {
                        Ok(list) => list,
                        Err(e) => {
                            failures.push(format!("enumerating {codec:?} encoders: {e:#}"));
                            continue;
                        }
                    };
                if activators.is_empty() {
                    // Some Intel driver generations register their Quick Sync
                    // encoder without the "hardware" flag, which hides it from
                    // a hardware-only enumeration.
                    activators = enum_encoders_for(subtype, MFT_ENUM_FLAG_ALL)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(_, name)| looks_like_hardware(name))
                        .collect();
                }
                if activators.is_empty() {
                    log::info!("no hardware {codec:?} encoder found (this GPU may lack it)");
                    continue;
                }
                log::info!(
                    "hardware {codec:?} encoders found: {}",
                    activators
                        .iter()
                        .map(|(_, name)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );

                // Try every encoder, and for each one both the real size and
                // the 16-aligned one: Intel Quick Sync rejects sizes it can't
                // align, while NVIDIA encodes them fine.
                for (activate, name) in &activators {
                    let name = name.clone();
                    for (w, h) in size_candidates(width, height) {
                        let transform: IMFTransform = match activate.ActivateObject() {
                            Ok(t) => t,
                            Err(e) => {
                                failures.push(format!("{name}: cannot activate ({e})"));
                                break;
                            }
                        };
                        match Self::init(
                            transform,
                            Some(activate.clone()),
                            name.clone(),
                            (width, height),
                            (w, h),
                            fps,
                            bitrate_bps,
                            codec,
                        ) {
                            Ok(enc) => {
                                if (w, h) != (width, height) {
                                    log::warn!(
                                        "{name} only accepts {}x{}, so the picture is padded from {}x{} (the extra {}x{} pixels repeat the edge)",
                                        w,
                                        h,
                                        width,
                                        height,
                                        w - width,
                                        h - height
                                    );
                                }
                                log::info!("hardware {codec:?} encoder: {name}");
                                set_last_error("");
                                return Ok(enc);
                            }
                            Err(e) => {
                                // Give the *failed* attempt's session back too.
                                // A refused NVENC session is still allocated for a
                                // moment; leaving one behind per attempt is how a
                                // single bad connection used to poison every
                                // session that followed.
                                let _ = activate.ShutdownObject();
                                let reason = format!("{name} @ {w}x{h}: {e:#}");
                                log::debug!("hardware encoder candidate failed: {reason}");
                                failures.push(reason);
                            }
                        }
                    }
                }
            }
        }

        let msg = if failures.is_empty() {
            "no hardware encoder was enumerated — the graphics driver exposes none".to_string()
        } else {
            failures.join("; ")
        };
        log::warn!("no usable hardware encoder: {msg}");
        set_last_error(msg.clone());
        bail!("{msg}");
    }

    unsafe fn init(
        transform: IMFTransform,
        activate: Option<IMFActivate>,
        name: String,
        src: (usize, usize),
        enc: (usize, usize),
        fps: u32,
        bitrate_bps: u32,
        codec: Codec,
    ) -> Result<Self> {
        let (src_w, src_h) = src;
        let (w, h) = enc;

        // Async MFTs stay locked until the client unlocks them; synchronous
        // ones don't have the attribute at all.
        let attrs = transform.GetAttributes().context("encoder attributes")?;
        // The attribute only exists on async MFTs, so a lookup error means
        // "synchronous".
        let is_async = attrs
            .GetUINT32(&MF_TRANSFORM_ASYNC)
            .map(|v| v != 0)
            .unwrap_or(false);
        if is_async {
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .context("MF_TRANSFORM_ASYNC_UNLOCK")?;
        }
        // v0.3.42：MFT 级的低延迟开关，必须赶在 SetOutputType 之前下手。
        //
        // 以前只设了 `CODECAPI_AVLowLatencyMode`，那是编解码器层的开关；
        // MF 层还有一个独立的 `MF_LOW_LATENCY`，它才决定这只 MFT 要不要在
        // 内部攒一帧再吐。NVENC 的 MFT 默认是攒的（为了凑一个完整的
        // access unit），于是每帧凭空多出 16–33 ms ——在 30 fps 上就是整整
        // 一个帧间隔，用户感觉就是"手指动了，画面慢半拍"。
        //
        // 不是每只编码器都认这个属性（同步 MFT 常常直接报错），所以失败
        // 只记一条 debug：认得的是白捡一帧，不认的照旧。
        if let Err(e) = attrs.SetUINT32(&MF_LOW_LATENCY, 1) {
            log::debug!("{name}: MF_LOW_LATENCY not accepted ({e})");
        }

        // Output type first (async MFTs require that order). Encoders differ
        // in how much they accept here: Intel's rejects an explicit bitrate
        // on some driver versions, and a few want a profile spelled out.
        let mut accepted = false;
        let mut last_out_type_error: Option<windows::core::Error> = None;
        for attempt in 0..3 {
            // 最后一搏：把低延迟属性摘掉再问一次。它只是个属性字典里的键，
            // 正常情况不影响 SetOutputType，但万一某只驱动拿它当拒绝理由，
            // 宁可丢掉这一帧的收益，也不能掉到软件编码。
            if attempt >= 2 {
                attrs.DeleteItem(&MF_LOW_LATENCY).ok();
            }
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &codec.subtype())?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(w, h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(fps, 1))?;
            if attempt == 0 {
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            }
            if attempt >= 2 {
                // H.264 wants a spelled-out profile as the last resort.
                // HEVC/AV1 MFTs generally accept the plain subtype and have no
                // equivalent knob we reliably carry here; leave them alone.
                if codec == Codec::H264 {
                    out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
                }
            }
            match transform.SetOutputType(0, &out_type, 0) {
                Ok(()) => {
                    accepted = true;
                    break;
                }
                Err(e) => {
                    log::debug!("{name}: SetOutputType attempt {} failed ({e})", attempt + 1);
                    last_out_type_error = Some(e);
                }
            }
        }
        if !accepted {
            match last_out_type_error {
                Some(e) => bail!("SetOutputType ({codec:?}): {e}"),
                None => bail!("SetOutputType ({codec:?}) rejected"),
            }
        }

        let mftype = MFCreateMediaType()?;
        mftype.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mftype.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        mftype.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(w, h))?;
        mftype.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(fps, 1))?;
        mftype.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mftype.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        transform
            .SetInputType(0, &mftype, 0)
            .context("SetInputType (NV12)")?;

        // Low-latency knobs; every vendor honours a different subset, so
        // failures are logged and ignored.
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        if let Some(codec) = &codec_api {
            let _ = set_u32(
                codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            );
            let _ = set_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            let _ = set_bool(codec, &CODECAPI_AVLowLatencyMode, true);
            let _ = set_u32(codec, &CODECAPI_AVEncCommonRealTime, 1);
            // Intel's Quick Sync encoder enables B frames by default; they
            // reorder the output and add decode latency for no quality gain
            // in a low-latency stream.
            let _ = set_u32(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            // A fixed GOP guarantees the stream re-anchors itself with an IDR
            // even if AVEncVideoForceKeyFrame is ignored by the driver (some
            // NVIDIA MFTs do) - without it a lost reference frame freezes the
            // picture forever.
            //
            // v0.3.13: one second was too short. A 1080p IDR is ~100 KiB, and
            // on a 4 Mbit/s link that is 200 ms of solid transmission - every
            // single second the send queue gets flushed by one burst, and on
            // a half-duplex 2.4 GHz link the packets behind it pay for it in
            // jitter. Two seconds halves both the burst frequency and its
            // share of the budget. TCP never drops a frame, so a longer GOP
            // costs nothing in correctness; the only price is half a second
            // more to repaint after a reconnect.
            let _ = set_u32(codec, &CODECAPI_AVEncMPVGOPSize, fps.max(1) * 2);

            // --- 画质下限（v0.3.40）-------------------------------------
            // 这三个键解决的是同一个现象：CBR 在"预算不够"时不会告诉你，
            // 它只会把 QP 一路拉高。1080x2400@60 上 3 Mbit/s 的预算会把 QP
            // 顶到 40-51，8x8 块内的像素被量化成同一个值，暗色壁纸和渐变
            // 背景于是出现成片的方块（用户说的"微弱黑块"），deblocking 只
            // 能把块边磨平，磨不掉块内的塌陷。
            //
            // MaxQP 给量化设一个上限：宁可短暂超出目标码率，也不许把画面
            // 糊成一片。40 是实测的折中点——再低（38）会让 IDR 大到 3 倍、
            // 在窄带上反而更容易卡；再高（45）暗部就开始塌。
            let _ = set_u32(codec, &CODECAPI_AVEncVideoMaxQP, 40);
            // NVENC 默认的 adaptive mode 会"码率不够先降分辨率"，那正是
            // 整体发糊的来源。改成 None：清晰度优先，让帧率/码率去吸收。
            let _ = set_u32(codec, &CODECAPI_AVEncAdaptiveMode, eAVEncAdaptiveMode_None.0 as u32);
            // 0=最快 100=最慢最细。60 让 NVENC 从 P1 走到 P3 附近，每帧多
            // 2-4 ms，换来更细的量化与运动搜索——这是本版本唯一拿延迟换
            // 画质的地方，其余改动都是零代价。
            let _ = set_u32(codec, &CODECAPI_AVEncCommonQualityVsSpeed, 60);
            // v0.3.42：参考帧只留一帧。
            //
            // 桌面流是一路向前的，两帧之前的东西用不上：多留参考帧只会让
            // 编码器晚一点确认"这一帧不会再被改"，还让 IDR 变大（每多一帧
            // 参考就多一份状态要写）。对 1080p 桌面，从 4 帧收到 1 帧通常
            // 省 1-3 ms 编码延迟，IDR 也会小一成左右。
            let _ = set_u32(codec, &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
        }

        let events = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .context("encoder has no event generator")?,
            )
        } else {
            None
        };
        let out_info = transform
            .GetOutputStreamInfo(0)
            .context("GetOutputStreamInfo")?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        log::debug!(
            "{name}: {} MFT, {}x{} encoding {}x{} source",
            if is_async { "async" } else { "synchronous" },
            w,
            h,
            src_w,
            src_h
        );

        Ok(Self {
            transform,
            activate,
            events,
            codec: codec_api,
            width: w,
            height: h,
            src_width: src_w,
            src_height: src_h,
            nv12: Vec::new(),
            pts_us: 0,
            step_us: 1_000_000 / fps.max(1) as u64,
            need_input: false,
            pending: Vec::new(),
            out_info,
            fps,
            bitrate_bps,
            params: Vec::new(),
            force_idr: false,
            force_idr_ignored: false,
            force_idr_misses: 0,
            name,
            video_codec: codec,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The codec this MFT actually ended up encoding as. The server hello
    /// echoes this back to the viewer so it picks the right decoder.
    pub fn codec(&self) -> Codec {
        self.video_codec
    }

    /// True when `frame` can't be fed to this encoder without rebuilding it.
    pub fn needs_rebuild(&self, frame: &Frame) -> bool {
        (frame.width & !1) as usize != self.src_width
            || (frame.height & !1) as usize != self.src_height
    }

    pub fn encode(&mut self, frame: &Frame, force_keyframe: bool) -> Result<Vec<u8>> {
        // v0.3.44: `force_keyframe` is honoured now, but only through the
        // input sample (see `build_sample`) - never through ICodecAPI. It is
        // armed for exactly one frame: leaking it into the next one would
        // turn a client that retries into an all-IDR stream, which at 4 Mbit/s
        // means no stream at all.
        self.force_idr = force_keyframe;
        self.bgra_to_nv12(frame);
        self.pts_us += self.step_us;
        let mut out = unsafe {
            if self.events.is_some() {
                self.encode_async()?
            } else {
                self.encode_sync()?
            }
        };
        self.force_idr = false;
        self.ensure_idr_params(&mut out);
        // Did the driver actually comply? An asynchronous MFT answers with
        // packets for *earlier* frames, so one miss proves nothing; three in
        // a row while every frame is being requested is a driver that reads
        // neither attribute. Latch that once instead of warning per frame.
        if force_keyframe {
            if scan_nals(&out).iter().any(|&(_, _, t)| t == 5) {
                self.force_idr_misses = 0;
            } else {
                self.force_idr_misses += 1;
                if self.force_idr_misses >= 3 && !self.force_idr_ignored {
                    self.force_idr_ignored = true;
                    log::warn!(
                        "{}: per-sample force-keyframe ignored by this driver; \
                         IDRs stay on the natural GOP, so recovery after a \
                         dropped frame is slower than requested",
                        self.name
                    );
                }
            }
        }
        Ok(out)
    }

    /// Applies a live retune from the client's rate control without tearing
    /// the MFT down (a teardown costs an IDR plus a pipeline stall).
    pub fn set_rate(&mut self, fps: u32, bitrate_bps: u32) {
        self.fps = fps;
        self.step_us = 1_000_000 / fps.max(1) as u64;
        self.bitrate_bps = bitrate_bps;
        if let Some(codec) = &self.codec {
            unsafe {
                let _ = set_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps);
            }
        }
    }

    /// Makes every IDR self-contained. Media Foundation encoders emit SPS/PPS
    /// with the first access unit only; a decoder that joins mid-stream (the
    /// tablet's watchdog rebuild) then receives IDRs it cannot interpret and
    /// paints a frozen green frame — exactly while the screen is idle, because
    /// that is when nothing else arrives to overwrite the garbage. Caching the
    /// parameter sets and re-attaching them to every IDR fixes this
    /// regardless of what the driver decides to do.
    fn ensure_idr_params(&mut self, out: &mut Vec<u8>) {
        // NAL-type knowledge is codec-specific:
        //   H.264: SPS=7, PPS=8, IDR=5
        //   H.265/HEVC: VPS=32, SPS=33, PPS=34, IDR_W_RADL=19 / IDR_N_LP=20
        //   AV1: uses OBUs, not NALs - this re-attach dance does not apply.
        match self.video_codec {
            Codec::H264 => {
                let nals = scan_nals(out);
                let has_sps = nals.iter().any(|&(_, _, t)| t == 7);
                let has_pps = nals.iter().any(|&(_, _, t)| t == 8);
                if has_sps && has_pps {
                    let s = nals
                        .iter()
                        .find(|&&(_, _, t)| t == 7)
                        .map(|&(s, _, _)| s)
                        .unwrap_or(0);
                    let e = nals
                        .iter()
                        .find(|&&(_, _, t)| t == 8)
                        .map(|&(_, e, _)| e)
                        .unwrap_or(out.len());
                    self.params = out[s..e.max(s)].to_vec();
                    return;
                }
                if nals.iter().any(|&(_, _, t)| t == 5) && !self.params.is_empty() {
                    let mut with = std::mem::take(&mut self.params);
                    with.extend_from_slice(out);
                    *out = with;
                }
            }
            Codec::H265 => {
                let nals = scan_nals(out);
                // HEVC NAL header is two bytes: (forbidden_zero_bit << 7) |
                // (nal_unit_type << 1) | nuh_layer_id. scan_nals reads only the
                // low 5 bits as if it were H.264, so the type it returns is
                // doubled and shifted - mask it back to the real type.
                let real = |t: u8| (t >> 1) & 0x3F;
                let has_vps = nals.iter().any(|&(_, _, t)| real(t) == 32);
                let has_sps = nals.iter().any(|&(_, _, t)| real(t) == 33);
                let has_pps = nals.iter().any(|&(_, _, t)| real(t) == 34);
                if has_vps && has_sps && has_pps {
                    let s = nals
                        .iter()
                        .find(|&&(_, _, t)| real(t) == 32)
                        .map(|&(s, _, _)| s)
                        .unwrap_or(0);
                    let e = nals
                        .iter()
                        .find(|&&(_, _, t)| real(t) == 34)
                        .map(|&(_, e, _)| e)
                        .unwrap_or(out.len());
                    self.params = out[s..e.max(s)].to_vec();
                    return;
                }
                if nals.iter().any(|&(_, _, t)| matches!(real(t), 19..=20))
                    && !self.params.is_empty()
                {
                    let mut with = std::mem::take(&mut self.params);
                    with.extend_from_slice(out);
                    *out = with;
                }
            }
            Codec::Av1 => {
                // AV1 Bitstream contains its own sequence header in-band;
                // there is no separate SPS/PPS to re-attach. Do nothing.
            }
        }
    }

    unsafe fn encode_async(&mut self) -> Result<Vec<u8>> {
        // Every wait below is bounded: a driver that stops posting events
        // (Intel Quick Sync after a bad state change) must end up as an
        // error the server can recover from, never as a stream thread that
        // sits there forever while the tablet waits for frames.
        let deadline = Instant::now() + Duration::from_secs(2);
        let stalled = || anyhow!("hardware encoder stalled (no reply for 2s)");
        // Wait until the MFT asks for input, collecting any backlog it hands
        // back meanwhile (packets for earlier frames).
        while !self.need_input {
            if Instant::now() > deadline {
                return Err(stalled());
            }
            match self.wait_event()? {
                Ev::NeedInput => self.need_input = true,
                Ev::HaveOutput => self.stash_output()?,
                Ev::Other => {}
            }
        }
        // Feed the frame.
        let sample = self.build_sample()?;
        self.transform
            .ProcessInput(0, &sample, 0)
            .map_err(|e| anyhow!("hardware encoder rejected input: {e}"))?;
        self.need_input = false;
        // Wait for this frame's packet; the trailing NeedInput marks its end.
        let mut out = std::mem::take(&mut self.pending);
        loop {
            if Instant::now() > deadline {
                return Err(stalled());
            }
            match self.wait_event()? {
                Ev::HaveOutput => {
                    // A false return means the MFT asked for a stream
                    // renegotiation instead of handing over a packet; give
                    // up on this frame so the next one encodes cleanly.
                    if !self.take_output(&mut out)? {
                        break;
                    }
                }
                Ev::NeedInput => {
                    self.need_input = true;
                    break;
                }
                Ev::Other => {}
            }
        }
        Ok(out)
    }

    unsafe fn encode_sync(&mut self) -> Result<Vec<u8>> {
        // Drain whatever earlier frames produced *before* feeding this one. A
        // synchronous MFT blocks inside ProcessInput until its output queue
        // has room, and this loop is the only consumer of that queue: feeding
        // first deadlocks the stream (the encoder thread stops for good while
        // capture, the network threads and the logger keep running, which is
        // exactly the "picture freezes but the session is alive" report).
        let mut out = std::mem::take(&mut self.pending);
        loop {
            match self.take_output(&mut out)? {
                true => {}
                false => break,
            }
        }
        let sample = self.build_sample()?;
        self.transform
            .ProcessInput(0, &sample, 0)
            .map_err(|e| anyhow!("hardware encoder rejected input: {e}"))?;
        // Collect this frame's packet when it is ready; a sync MFT answers
        // NEED_MORE_INPUT immediately instead of blocking, so this stays
        // bounded in time.
        loop {
            match self.take_output(&mut out)? {
                true => {}
                false => break,
            }
        }
        Ok(out)
    }

    unsafe fn build_sample(&self) -> Result<IMFSample> {
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(self.nv12.len() as u32)?;
        let mut dst: *mut u8 = std::ptr::null_mut();
        let mut max = 0u32;
        let mut cur = 0u32;
        buffer.Lock(&mut dst, Some(&mut max), Some(&mut cur))?;
        std::ptr::copy_nonoverlapping(self.nv12.as_ptr(), dst, self.nv12.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(self.nv12.len() as u32)?;
        sample.AddBuffer(&buffer)?;
        let hns = (self.pts_us.saturating_sub(self.step_us) * 10) as i64;
        sample.SetSampleTime(hns)?;
        sample.SetSampleDuration((self.step_us * 10) as i64)?;
        if self.force_idr {
            // Two attributes for one intent, deliberately. The documented
            // per-sample switch is CODECAPI_AVEncVideoForceKeyFrame and NVENC
            // honours it; MFSampleExtension_CleanPoint is the older hint that
            // Intel's MFT looks at. Both are plain attributes on the sample
            // *we* built - no method is called on the live transform, so the
            // failure mode that froze the 低配笔电 cannot happen through this
            // path. A driver that reads neither ignores them and simply keeps
            // its natural GOP.
            let _ = sample.SetUINT32(&CODECAPI_AVEncVideoForceKeyFrame, 1);
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        }
        Ok(sample)
    }

    /// Waits for the next meaningful event, with a deadline.
    unsafe fn wait_event(&self) -> Result<Ev> {
        let Some(events) = &self.events else {
            return Ok(Ev::NeedInput);
        };
        let deadline = Instant::now() + EVENT_TIMEOUT;
        // Encoder events usually arrive within a millisecond. A short spin
        // catches the fast ones without burning a core: 600µs of spinning on
        // every frame cost the 低配笔电 (4 cores, shared with capture and encode)
        // more than it saved, so it is now a token 120µs before napping.
        let spin_until = Instant::now() + Duration::from_micros(120);
        loop {
            match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                Ok(ev) => return Ok(classify(&ev)),
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() > deadline {
                        bail!("hardware encoder timed out");
                    }
                    if Instant::now() < spin_until {
                        std::hint::spin_loop();
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Fetches one encoded packet from the MFT and appends it to `out`.
    /// Returns false when the MFT had nothing for us yet.
    unsafe fn take_output(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        // Encoders that don't provide their own samples need a buffer that is
        // at least the size the MFT reported.
        let supplies = self.owner_sample();
        let provided = if supplies {
            None
        } else {
            Some(self.make_output_sample()?)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(provided.clone()),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        match self.transform.ProcessOutput(0, &mut buffers, &mut status) {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            // Intel Quick Sync renegotiates its output type once the first
            // frames are in (it picks profile/level then); re-apply our type
            // and let the caller try again on the next frame.
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                log::debug!("{}: output stream change; renegotiating", self.name);
                self.renegotiate_output()?;
                return Ok(false);
            }
            Err(e) => return Err(anyhow!("ProcessOutput: {e}")),
        }
        // The MFT either hands back its own sample or fills the one we gave
        // it (in which case pSample can come back empty).
        let mut sample = std::mem::ManuallyDrop::take(&mut buffers[0].pSample);
        if sample.is_none() {
            sample = provided;
        }
        let Some(sample) = sample else {
            return Ok(false);
        };
        let contiguous = sample.ConvertToContiguousBuffer()?;
        let mut src: *mut u8 = std::ptr::null_mut();
        let mut cur = 0u32;
        contiguous.Lock(&mut src, None, Some(&mut cur))?;
        if cur > 0 {
            out.extend_from_slice(std::slice::from_raw_parts(src, cur as usize));
        }
        contiguous.Unlock()?;
        Ok(cur > 0)
    }

    fn owner_sample(&self) -> bool {
        let provides = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32;
        let can = MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32;
        self.out_info.dwFlags & provides != 0 || self.out_info.dwFlags & can != 0
    }

    /// Re-offers the H.264 output type after MF_E_TRANSFORM_STREAM_CHANGE.
    /// If the encoder refuses our exact type, it gets to propose one and we
    /// only override the geometry and frame rate it must keep.
    unsafe fn renegotiate_output(&mut self) -> Result<()> {
        let _ = self.transform.SetOutputType(0, None, 0);        let offered = MFCreateMediaType()?;
        offered.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        offered.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        offered
            .SetUINT64(&MF_MT_FRAME_SIZE, pack_size(self.width, self.height))?;
        offered.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(self.fps, 1))?;
        offered.SetUINT32(&MF_MT_AVG_BITRATE, self.bitrate_bps)?;
        let applied = match self.transform.SetOutputType(0, &offered, 0) {
            Ok(()) => true,
            Err(e) => {
                log::debug!("{}: renegotiation with our type failed ({e}); using the encoder's proposal", self.name);
                false
            }
        };
        if !applied {
            let proposal = self
                .transform
                .GetOutputAvailableType(0, 0)
                .context("GetOutputAvailableType during renegotiation")?;
            proposal.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(self.width, self.height))?;
            proposal.SetUINT64(&MF_MT_FRAME_RATE, pack_rate(self.fps, 1))?;
            self.transform
                .SetOutputType(0, &proposal, 0)
                .context("SetOutputType (encoder proposal)")?;
        }
        self.out_info = self
            .transform
            .GetOutputStreamInfo(0)
            .context("GetOutputStreamInfo after renegotiation")?;
        // The encoder will re-emit NeedInput once it is ready again.
        self.need_input = false;
        // Stream parameters changed after this point, so everything until the
        // next IDR is undecodable for the client. The GOP set at open time
        // (one second) puts that IDR out on its own; forcing one here would
        // mean poking CODECAPI on a running MFT, which is what hung Intel
        // Quick Sync in the first place.
        Ok(())
    }

    unsafe fn make_output_sample(&self) -> Result<IMFSample> {
        let size = self.out_info.cbSize.max(self.nv12.len() as u32 / 8).max(64 * 1024);
        let sample = MFCreateSample()?;
        let buffer = MFCreateMemoryBuffer(size)?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }

    /// Stashes a packet that arrived while the encoder wasn't ready yet.
    unsafe fn stash_output(&mut self) -> Result<()> {
        let mut tmp = std::mem::take(&mut self.pending);
        self.take_output(&mut tmp)?;
        self.pending = tmp;
        Ok(())
    }

    /// BGRA -> NV12 (BT.601 full range, same as the software encoder path).
    /// Works for any source size: when the encoder needs 16-aligned
    /// dimensions the last row/column is repeated instead of cropping.
    ///
    /// Written as a single pass straight into the NV12 buffer. The previous
    /// version built a Y plane and a chroma plane as two temporary Vecs (one
    /// boxed closure per pixel) and then copied both in: on a 4-core laptop
    /// that was 8-15 ms per 1680x1050 frame, which capped the whole stream.
    fn bgra_to_nv12(&mut self, frame: &Frame) {
        let w = self.width;
        let h = self.height;
        let src_w = frame.width as usize;
        let src_h = frame.height as usize;
        if w == 0 || h == 0 || src_w == 0 || src_h == 0 {
            return;
        }
        if frame.bgra.len() < src_w * src_h * 4 {
            return;
        }
        let bgra = &frame.bgra;
        let cw = w / 2;
        let ch = h / 2;
        let ys = w * h;
        let cs = cw * 2 * ch;
        if self.nv12.len() != ys + cs {
            self.nv12.resize(ys + cs, 0);
        }
        let (y_plane, uv_plane) = self.nv12.split_at_mut(ys);
        // Fast path when the capture already has the encoder's geometry (the
        // normal case): skip the per-pixel clamping entirely.
        let exact = src_w == w && src_h == h;
        let clamp_x = |x: usize| if exact { x } else { x.min(src_w - 1) };
        use rayon::prelude::*;
        y_plane
            .par_chunks_mut(w)
            .enumerate()
            .for_each(|(y, row)| {
                let sy = if exact { y } else { y.min(src_h - 1) };
                let base = sy * src_w * 4;
                for (x, px) in row.iter_mut().enumerate() {
                    let i = base + clamp_x(x) * 4;
                    let b = bgra[i] as u32;
                    let g = bgra[i + 1] as u32;
                    let r = bgra[i + 2] as u32;
                    // BT.601 **limited** range (16-235), v0.3.40.
                    //
                    // 旧代码这里没有 +16：Y 送的是全范围 0-255，而下面的 U/V
                    // 系数 (-38/-74/112) 本来就是 limited 的那一套。于是同一帧
                    // 里亮度是全范围、色度是有限范围，而 H.264 默认按 limited
                    // 解释 → 解码端把 Y=0..255 当 16..235 拉伸，暗部 16 以下
                    // 全塌成纯黑、整体对比度被抬高约 16%。深色壁纸和暗部渐变
                    // 因此丢掉细节，看起来就是"微弱的黑块"。
                    //
                    // 66+129+25 = 220，白色算出来是 219，加 16 正好 235（上限），
                    // 黑色是 0+16 = 16（下限），不需要额外的钳位。
                    *px = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                }
            });
        if cw == 0 || ch == 0 {
            return;
        }
        uv_plane
            .par_chunks_mut(cw * 2)
            .enumerate()
            .for_each(|(cy, row)| {
                let sy0 = cy * 2;
                let sy1 = (sy0 + 1).min(src_h - 1);
                let sy0 = if exact { sy0 } else { sy0.min(src_h - 1) };
                let base0 = sy0 * src_w * 4;
                let base1 = sy1 * src_w * 4;
                for cx in 0..cw {
                    // 2x2 average, v0.3.40. 旧代码每个 2x2 块只取左上角那一个
                    // 像素，等于对色度做点采样：Windows 的文字带 ClearType 子
                    // 像素，图标边缘也有彩色过渡，点采样把这些变成错位的色斑
                    // 和"彩边黑边"。取平均既消掉混叠，也把色度相位对齐到块中心。
                    let ix0 = clamp_x(cx * 2) * 4;
                    let ix1 = clamp_x(cx * 2 + 1) * 4;
                    let p00 = base0 + ix0;
                    let p01 = base0 + ix1;
                    let p10 = base1 + ix0;
                    let p11 = base1 + ix1;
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
                    // 系数按 4 个像素求和缩放（>>10 = /4/256），+512 是四舍五入。
                    row[cx * 2] = (((-38 * sr - 74 * sg + 112 * sb + 512) >> 10) + 128) as u8;
                    row[cx * 2 + 1] = (((112 * sr - 94 * sg - 18 * sb + 512) >> 10) + 128) as u8;
                }
            });
    }
}

impl std::fmt::Debug for HwEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HwEncoder({} {}x{})", self.name, self.width, self.height)
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            // Order matters, and every step matters. `FLUSH` alone (what
            // v0.3.15 did) drains the queue but leaves the NVENC session
            // allocated: the driver only reclaims it when the activation
            // object is shut down, and a GeForce has room for exactly one.
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.transform.SetOutputType(0, None, 0);
            let _ = self.transform.SetInputType(0, None, 0);
            if let Some(activate) = self.activate.take() {
                match activate.ShutdownObject() {
                    Ok(()) => log::debug!("{}: encoder session released", self.name),
                    Err(e) => log::warn!("{}: could not release the encoder session: {e}", self.name),
                }
            }
        }
    }
}

unsafe fn classify(ev: &IMFMediaEvent) -> Ev {
    match ev.GetType() {
        Ok(t) if t == METransformNeedInput.0 as u32 => Ev::NeedInput,
        Ok(t) if t == METransformHaveOutput.0 as u32 => Ev::HaveOutput,
        _ => Ev::Other,
    }
}

unsafe fn activate_name(activate: &IMFActivate) -> Option<String> {
    let attrs: IMFAttributes = activate.cast().ok()?;
    let mut pw = PWSTR::null();
    let mut len = 0u32;
    attrs
        .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
        .ok()?;
    let name = pw.to_string().ok();
    CoTaskMemFree(Some(pw.as_ptr().cast()));
    name
}

/// Enumerate registered video encoders whose *output* subtype matches `want`.
/// This is how we tell H.264 NVENC from an HEVC / AV1 MFT: both can be
/// registered, and only the subtype discriminates them.
unsafe fn enum_encoders_for(
    want: GUID,
    flags: MFT_ENUM_FLAG,
) -> Result<Vec<(IMFActivate, String)>> {
    let out_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: want,
    };
    let mut count = 0u32;
    let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
    MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        None,
        Some(&out_type),
        &mut acts,
        &mut count,
    )
    .context("MFTEnumEx failed")?;
    let list: Vec<(IMFActivate, String)> = if acts.is_null() || count == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(acts, count as usize)
            .iter()
            .flatten()
            .map(|a| {
                (
                    a.clone(),
                    activate_name(a).unwrap_or_else(|| "unnamed encoder".into()),
                )
            })
            .collect()
    };
    if !acts.is_null() {
        CoTaskMemFree(Some(acts.cast()));
    }
    Ok(list)
}

/// Vendor encoders found in a full (not hardware-filtered) scan. Microsoft's
/// entry is the CPU-only Media Foundation encoder and never helps here.
fn looks_like_hardware(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let vendor = ["intel", "nvidia", "amd", "advanced micro devices", "hardware", "qsv", "nvenc", "amf"]
        .iter()
        .any(|k| n.contains(k));
    vendor && !n.contains("microsoft")
}

fn pack_size(w: usize, h: usize) -> u64 {
    ((w as u64) << 32) | h as u64
}

fn pack_rate(num: u32, den: u32) -> u64 {
    ((num as u64) << 32) | den as u64
}

unsafe fn variant(kind: VARENUM, raw: i64) -> VARIANT {
    let mut var: VARIANT = std::mem::zeroed();
    let inner = VARIANT_0_0 {
        vt: kind,
        wReserved1: 0,
        wReserved2: 0,
        wReserved3: 0,
        Anonymous: VARIANT_0_0_0 { lVal: raw as i32 },
    };
    var.Anonymous = VARIANT_0 {
        Anonymous: std::mem::ManuallyDrop::new(inner),
    };
    var
}

unsafe fn set_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    codec
        .SetValue(key, &variant(VT_I4, value as i64))
        .map_err(anyhow::Error::from)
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
        Anonymous: std::mem::ManuallyDrop::new(inner),
    };
    codec.SetValue(key, &var).map_err(anyhow::Error::from)
}

/// Scans an Annex-B buffer for NAL units, returning (start, end, type) where
/// start includes the leading start code (3 or 4 bytes) and end is the start
/// of the next start code (or EOF). H.264 NAL types we care about:
/// 5 = IDR slice, 7 = SPS, 8 = PPS.
fn scan_nals(data: &[u8]) -> Vec<(usize, usize, u8)> {
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (payload, start-code start)
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let sc_start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((i + 3, sc_start));
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &(payload, sc))| {
            let end = starts
                .get(k + 1)
                .map(|&(_, next_sc)| next_sc)
                .unwrap_or(data.len());
            let t = if payload < data.len() {
                data[payload] & 0x1f
            } else {
                0
            };
            (sc, end, t)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tries every hardware encoder on this machine, Intel Quick Sync
    /// included, so the compatibility ladder can be checked on a desktop
    /// before it ships to a laptop that only has an Intel iGPU.
    #[test]
    fn probe_every_encoder() {
        // MFT activation needs COM and the media platform; `new` does this
        // itself, this test enumerates first.
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        }
        let list = unsafe { enum_encoders_for(MFVideoFormat_H264, MFT_ENUM_FLAG_HARDWARE) }
            .unwrap_or_default();
        eprintln!("{} hardware encoder(s)", list.len());
        for (activate, name) in list {
            let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{name}: activate failed ({e})");
                    continue;
                }
            };
            match unsafe {
                HwEncoder::init(
                    transform,
                    Some(activate),
                    name.clone(),
                    (1280, 720),
                    (1280, 720),
                    30,
                    4_000_000,
                    Codec::H264,
                )
            }
            {
                Ok(mut enc) => {
                    let frame = Frame {
                        width: 1280,
                        height: 720,
                        bgra: vec![128u8; 1280 * 720 * 4],
                        gpu: None,
                    };
                    match enc.encode(&frame, true) {
                        Ok(d) => eprintln!("{name}: OK, {} bytes", d.len()),
                        Err(e) => eprintln!("{name}: init OK but encode failed ({e:#})"),
                    }
                }
                Err(e) => eprintln!("{name}: init failed ({e:#})"),
            }
        }
    }

    /// Feeds synthetic frames through the real hardware MFT to verify the
    /// async event loop, NV12 conversion and keyframe forcing all work.
    /// The streaming loop reaches a keyframe by driving the live encoder
    /// forward to its scheduled IDR instead of poking CODECAPI. That only
    /// works if the GOP set at open time really does produce an IDR inside
    /// one GOP worth of frames - check it on the encoder this machine has.
    #[test]
    fn idr_arrives_inside_one_gop() {
        let fps = 60u32;
        let (w, h) = (1080u32, 1728u32);
        let mut encoder = match HwEncoder::new(w, h, fps, 9_000_000, &[Codec::H264]) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("no hardware encoder on this machine ({e:#}); skipping");
                return;
            }
        };
        eprintln!("encoder: {}", encoder.name());
        let mut frame = Frame {
            width: w,
            height: h,
            bgra: vec![0u8; (w * h * 4) as usize],
            gpu: None,
        };
        for y in 0..h as usize {
            for x in 0..w as usize {
                let o = (y * w as usize + x) * 4;
                frame.bgra[o] = (x % 256) as u8;
                frame.bgra[o + 1] = (y % 256) as u8;
                frame.bgra[o + 2] = 128;
                frame.bgra[o + 3] = 255;
            }
        }
        let first = encoder.encode(&frame, false).expect("encode");
        eprintln!("first frame: {} bytes, idr={}", first.len(), super::super::encoder::has_idr(&first));
        let mut frames = 0u32;
        loop {
            frames += 1;
            let data = encoder.encode(&frame, false).expect("encode");
            if super::super::encoder::has_idr(&data) {
                eprintln!("IDR after {frames} repeated frames ({} KiB)", data.len() / 1024);
                break;
            }
            assert!(
                frames < fps * 3,
                "no IDR after {frames} frames: this encoder ignores its GOP size"
            );
        }
    }

    fn encode_synthetic_frames() {
        let mut encoder = match HwEncoder::new(1280, 720, 30, 4_000_000, &[Codec::H264]) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("no hardware encoder on this machine ({e:#}); skipping");
                return;
            }
        };
        eprintln!("encoder: {}", encoder.name());
        let mut frame = Frame {
            width: 1280,
            height: 720,
            bgra: vec![0u8; 1280 * 720 * 4],
            gpu: None,
        };
        let mut packets = 0usize;
        let mut bytes = 0usize;
        for i in 0..12u32 {
            // Animate a gradient so the encoder always has fresh content.
            for y in 0..720usize {
                let v = ((y + i as usize * 10) % 256) as u8;
                for x in 0..1280usize {
                    let o = (y * 1280 + x) * 4;
                    frame.bgra[o] = (x % 256) as u8;
                    frame.bgra[o + 1] = v;
                    frame.bgra[o + 2] = (i as u8).wrapping_add(y as u8);
                    frame.bgra[o + 3] = 255;
                }
            }
            let t0 = Instant::now();
            let data = encoder.encode(&frame, i == 0).expect("encode");
            eprintln!(
                "frame {i}: {} bytes in {:.1} ms",
                data.len(),
                t0.elapsed().as_secs_f64() * 1e3
            );
            packets += usize::from(!data.is_empty());
            bytes += data.len();
        }
        assert!(packets >= 5, "only {packets} packets for 12 frames");
        eprintln!("total: {packets} packets, {bytes} bytes");
    }
}
