//! NVIDIA NVENC SDK FFI bindings, loaded at runtime from `nvEncodeAPI64.dll`.
//!
//! Bypasses the Media Foundation MFT layer (which ignores `force-keyframe` on
//! the AV1 MFT) and talks to the driver directly, like Sunshine does. The
//! encoder produces AV1 / HEVC / H.264 bitstreams from NV12 input frames.
//!
//! All calls are `unsafe` FFI into the NVENC driver; session lifecycle is
//! owned by [`NvencEncoder`] and released on `Drop`.
#![cfg(windows)]
#![allow(non_camel_case_types)]
// Module is registered but not yet wired into the encoder pipeline; many
// symbols are intentionally unused until the integration step.
#![allow(dead_code)]

use std::ffi::c_void;
use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use libloading::{Library, Symbol};
use windows::core::GUID;

use crate::hw_encoder::Codec;

// On x86_64-pc-windows-gnu there is only one calling convention; `extern
// "system"` resolves to stdcall on 32-bit and the native win64 convention
// on 64-bit — matching what NVENC's `__stdcall` exports actually are.

// ---------------------------------------------------------------------------
// NVENC API version & struct version constants (from nvEncodeAPI.h)
// ---------------------------------------------------------------------------

/// `NVENCAPI_VERSION = (MAJOR << 4) | MINOR`. We target SDK 12.0 / 0xC0.
const NVENCAPI_VERSION: u32 = (12 << 4) | 0;

/// `NV_ENCODE_API_FUNCTION_LIST_VER = (NVENCAPI_STRUCT_VERSION << 4)`.
/// NVENCAPI_STRUCT_VERSION for 12.0 is 0xD, so version = 0xD0.
const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = 0xD0;

macro_rules! nv_enc_struct_version {
    ($v:expr) => {
        ($v) << 4
    };
}

const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nv_enc_struct_version!(8);
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nv_enc_struct_version!(10);
const NV_ENC_CONFIG_VER: u32 = nv_enc_struct_version!(14);
const NV_ENC_PRESET_CONFIG_VER: u32 = nv_enc_struct_version!(8);
const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = nv_enc_struct_version!(8);
const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = nv_enc_struct_version!(8);
const NV_ENC_PIC_PARAMS_VER: u32 = nv_enc_struct_version!(9);
const NV_ENC_LOCK_BITSTREAM_VER: u32 = nv_enc_struct_version!(9);
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nv_enc_struct_version!(8);

const NVENC_INFINITE_GOPLENGTH: u32 = 0x7FFFFFFF;

// ---------------------------------------------------------------------------
// Status codes & enums
// ---------------------------------------------------------------------------

const NV_ENC_SUCCESS: u32 = 0;
const NV_ENC_ERR_NO_ENCODE_DEVICE: u32 = 1;
const NV_ENC_ERR_UNSUPPORTED_DEVICE: u32 = 2;
const NV_ENC_ERR_INVALID_ENCODERDEVICE: u32 = 3;
const NV_ENC_ERR_INVALID_DEVICE: u32 = 4;
const NV_ENC_ERR_DEVICE_NOT_EXIST: u32 = 5;
const NV_ENC_ERR_INVALID_PTR: u32 = 6;
const NV_ENC_ERR_INVALID_PARAM: u32 = 8;
const NV_ENC_ERR_OUT_OF_MEMORY: u32 = 10;
const NV_ENC_ERR_UNSUPPORTED_PARAM: u32 = 12;
const NV_ENC_ERR_INVALID_VERSION: u32 = 16;
const NV_ENC_ERR_INVALID_CALL: u32 = 18;

/// `NV_ENC_BUFFER_FORMAT_NV12` = 'NV12' little-endian = 0x3231564E.
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 0x3231564E;
/// `NV_ENC_DEVICE_TYPE_DIRECTX`.
const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0x10;
/// `NV_ENC_PIC_STRUCT_FRAME`.
const NV_ENC_PIC_STRUCT_FRAME: u32 = 0;
/// `NV_ENC_PIC_FLAG_FORCEIDR`.
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x1;
/// `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`.
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 2;
/// `NV_ENC_PARAMS_RC_CBR`.
const NV_ENC_PARAMS_RC_CBR: u32 = 1;

// ---------------------------------------------------------------------------
// GUID constants (from nvEncodeAPI.h)
// ---------------------------------------------------------------------------

const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
    0x6BC82762,
    0x4E3E,
    0x4800,
    [0x9B, 0xDF, 0x6F, 0x74, 0x5A, 0xDB, 0x45, 0x86],
);

const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
    0x790CDC84,
    0x9547,
    0x4449,
    [0x86, 0xDB, 0x78, 0xB7, 0x64, 0xEB, 0x16, 0x84],
);

const NV_ENC_CODEC_AV1_GUID: GUID = GUID::from_values(
    0x7284F4A3,
    0x2395,
    0x44A8,
    [0xBE, 0x94, 0x35, 0x0D, 0x22, 0x2E, 0x70, 0x1F],
);

const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
    0xE7D2B83E,
    0x60E6,
    0x4CFF,
    [0x9F, 0xD7, 0x75, 0x85, 0x0F, 0x04, 0x85, 0x04],
);

const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = GUID::from_values(
    0x6B6F8B6C,
    0x629F,
    0x4C4E,
    [0xBE, 0x9F, 0x2A, 0x0C, 0x54, 0x5B, 0x9D, 0xE8],
);

// ---------------------------------------------------------------------------
// Opaque NVENC types
// ---------------------------------------------------------------------------

/// `NV_ENC_INPUT_PTR` — opaque input buffer handle.
type NV_ENC_INPUT_PTR = *mut c_void;
/// `NV_ENC_OUTPUT_PTR` — opaque bitstream buffer handle.
type NV_ENC_OUTPUT_PTR = *mut c_void;
/// Encoder session pointer.
type NV_ENC_PTR = *mut c_void;

// ---------------------------------------------------------------------------
// Function pointer types (stdcall on Windows)
// ---------------------------------------------------------------------------

type FnOpenSessionEx = unsafe extern "system" fn(
    *mut NvEncOpenEncodeSessionExParams,
    *mut NV_ENC_PTR,
) -> u32;

type FnGetEncodeGuidCount = unsafe extern "system" fn(NV_ENC_PTR, *mut u32) -> u32;

type FnGetEncodeGuids = unsafe extern "system" fn(
    NV_ENC_PTR,
    *mut GUID,
    u32,
    *mut u32,
) -> u32;

type FnGetEncodeCaps = unsafe extern "system" fn(
    NV_ENC_PTR,
    GUID,
    *mut u32,
    *mut i32,
) -> u32;

type FnGetPresetConfigEx = unsafe extern "system" fn(
    NV_ENC_PTR,
    GUID,
    GUID,
    u32,
    *mut NvEncPresetConfig,
) -> u32;

type FnInitializeEncoder =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncInitializeParams) -> u32;

type FnCreateBitstreamBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncCreateBitstreamBuffer) -> u32;

type FnCreateInputBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncCreateInputBuffer) -> u32;

type FnDestroyInputBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_INPUT_PTR) -> u32;

type FnRegisterResource = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnUnregisterResource =
    unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnMapInputResource = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnUnmapInputResource =
    unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_INPUT_PTR) -> u32;

type FnLockInputBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncLockInputBuffer) -> u32;
type FnUnlockInputBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_INPUT_PTR) -> u32;

type FnEncodePicture =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncPicParams) -> u32;

type FnLockBitstream =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncLockBitstream) -> u32;
type FnUnlockBitstream =
    unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_OUTPUT_PTR) -> u32;

type FnRegisterAsyncEvent = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnUnregisterAsyncEvent = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;

type FnDestroyBitstreamBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_OUTPUT_PTR) -> u32;

type FnDestroyEncoder = unsafe extern "system" fn(NV_ENC_PTR) -> u32;
type FnCloseEncodeSession = unsafe extern "system" fn(NV_ENC_PTR) -> u32;
type FnInvalidateRefFrames = unsafe extern "system" fn(NV_ENC_PTR, u64) -> u32;
type FnReconfigureEncoder = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;

/// `NvEncodeAPICreateInstance` — the only export from `nvEncodeAPI64.dll`.
type NvEncodeApiCreateInstanceFn =
    unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> u32;

// ---------------------------------------------------------------------------
// NV_ENCODE_API_FUNCTION_LIST — the exact C layout, in SDK order.
//
// After `version; reserved;` the NVENC SDK exposes function pointers in a
// fixed order. We keep every slot the SDK defines (SDK 12) and pad the tail
// to a safe size so newer drivers writing more slots don't overflow.
// ---------------------------------------------------------------------------

#[repr(C)]
struct NvEncodeApiFunctionList {
    version: u32,
    reserved: u32,

    nv_enc_open_session_ex: FnOpenSessionEx,
    nv_enc_get_encode_guid_count: FnGetEncodeGuidCount,
    nv_enc_get_encode_guids: FnGetEncodeGuids,
    nv_enc_get_encode_profile_count: Option<unsafe extern "system" fn(NV_ENC_PTR, *mut u32) -> u32>,
    nv_enc_get_encode_profiles:
        Option<unsafe extern "system" fn(NV_ENC_PTR, GUID, u32, *mut u32, *mut u32) -> u32>,
    nv_enc_get_encode_caps: FnGetEncodeCaps,
    nv_enc_get_encode_preset_config:
        Option<unsafe extern "system" fn(NV_ENC_PTR, GUID, GUID, *mut c_void) -> u32>,
    nv_enc_get_encode_preset_config_ex: FnGetPresetConfigEx,
    nv_enc_initialize_encoder: FnInitializeEncoder,
    nv_enc_create_bitstream_buffer: FnCreateBitstreamBuffer,
    nv_enc_create_input_buffer: FnCreateInputBuffer,
    nv_enc_destroy_input_buffer: FnDestroyInputBuffer,
    nv_enc_register_resource: FnRegisterResource,
    nv_enc_unregister_resource: FnUnregisterResource,
    nv_enc_map_input_resource: FnMapInputResource,
    nv_enc_unmap_input_resource: FnUnmapInputResource,
    nv_enc_lock_input_buffer: FnLockInputBuffer,
    nv_enc_unlock_input_buffer: FnUnlockInputBuffer,
    nv_enc_encode_picture: FnEncodePicture,
    nv_enc_encode_picture_ex: Option<unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32>,
    nv_enc_lock_bitstream: FnLockBitstream,
    nv_enc_unlock_bitstream: FnUnlockBitstream,
    nv_enc_register_async_event: FnRegisterAsyncEvent,
    nv_enc_unregister_async_event: FnUnregisterAsyncEvent,
    nv_enc_destroy_bitstream_buffer: FnDestroyBitstreamBuffer,
    nv_enc_destroy_encoder: FnDestroyEncoder,
    nv_enc_close_encode_session: FnCloseEncodeSession,
    nv_enc_invalidate_ref_frames: FnInvalidateRefFrames,
    nv_enc_open_encode_session: Option<unsafe extern "system" fn(*mut c_void, NV_ENC_PTR) -> u32>,
    nv_enc_get_last_error_string: Option<unsafe extern "system" fn(NV_ENC_PTR) -> *const u8>,
    nv_enc_reconfigure_encoder: FnReconfigureEncoder,

    // Padding for SDK 13+ additions; drivers only write up to what they know.
    _tail: [*mut c_void; 32],
}

// ---------------------------------------------------------------------------
// #[repr(C)] structs (mirroring nvEncodeAPI.h SDK 12.0 layout)
// ---------------------------------------------------------------------------

/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncOpenEncodeSessionExParams {
    version: u32,
    device_type: u32,
    device: *mut c_void,
    reserved1: [u32; 16],
    api_version: u32,
    reserved2: [u32; 40],
}

/// `NV_ENC_RC_PARAMS` — rate control block. We keep the first ~32 u32 fields
/// (everything the preset config + our overrides touch) and pad the tail to a
/// safe size. The real struct is ~192 bytes in SDK 12.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncRcParams {
    rate_control_mode: u32,
    multi_pass: u32,
    whitelist: u32,
    average_bit_rate: u32,
    max_bit_rate: u32,
    target_quality: u32,
    vbv_buffer_size: u32,
    vbv_initial_delay: u32,
    vbv_max_pass: u32,
    vbv_buffer_size_initial: u32,
    enable_lookahead: u32,
    lookahead_depth: u32,
    lookahead_truncate: u32,
    aq: u32,
    temporal_aq: u32,
    spatial_aq: u32,
    weighted_pred: u32,
    prevent_unclassified: u32,
    strict_gop: u32,
    zero_reorder_delay: u32,
    output_buffers: u32,
    max_qp: u32,
    min_qp: u32,
    enforce_multi_pass: u32,
    qp_inter_p: u32,
    qp_intra: u32,
    qp_intra_1: u32,
    qp_intra_2: u32,
    qp_intra_3: u32,
    disable_hrd: u32,
    vfr: u32,
    hvs: u32,
    low_delay_keyframe_scale: u32,
    _tail: [u32; 56],
}

impl Default for NvEncRcParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_CONFIG` — version + profile + gop + rcParams + codec union tail.
/// The codec-specific tail is large; we pad it generously (AV1 config is the
/// biggest). The preset fill call writes through this buffer.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncConfig {
    version: u32,
    profile_guid: GUID,
    gop_length: u32,
    temporal_layer_count: u32,
    frame_interval_p: i32,
    max_ref_frames: u32,
    enable_intra_refresh: u32,
    intra_refresh_period: u32,
    intra_refresh_cnt: u32,
    intra_refresh_enable_qmap: u32,
    usage: u32,
    reserved1: [u32; 8],
    reserved2: [u32; 8],
    rc_params: NvEncRcParams,
    // Codec-specific union tail — big enough for AV1 config (largest).
    codec_specific: [u8; 1024],
}

impl Default for NvEncConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_PRESET_CONFIG`
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncPresetConfig {
    version: u32,
    preset_cfg: NvEncConfig,
    reserved: [u32; 256],
}

impl Default for NvEncPresetConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_INITIALIZE_PARAMS`
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncInitializeParams {
    version: u32,
    encode_guid: GUID,
    preset_guid: GUID,
    preset_cfg: *mut NvEncConfig,
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    report_slice_headers: u32,
    enable_picture_type_decision: u32,
    enable_intra_refresh: u32,
    enable_temporal_layering: u32,
    enable_async: u32,
    enable_weighted_prediction: u32,
    enable_dyn_res_change: u32,
    reserved1: [u32; 8],
    encode_config: *mut NvEncConfig,
    tuning_info: u32,
    reserved: [u32; 64],
}

impl Default for NvEncInitializeParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_CREATE_INPUT_BUFFER`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncCreateInputBuffer {
    version: u32,
    width: u32,
    height: u32,
    buffer_format: u32,
    reserved1: u32,
    output: NV_ENC_INPUT_PTR,
    reserved2: [u32; 64],
}

/// `NV_ENC_LOCK_INPUT_BUFFER`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncLockInputBuffer {
    version: u32,
    input_buffer: NV_ENC_INPUT_PTR,
    buffer_data_ptr: *mut c_void,
    pitch: u32,
    reserved: [u32; 64],
}

/// `NV_ENC_PIC_PARAMS`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncPicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    input_pitch: u32,
    input_offset: u32,
    output_offset: u32,
    input_time_stamp: u64,
    picture_struct: u32,
    encode_pic_flags: u32,
    input_buffer: NV_ENC_INPUT_PTR,
    output_bitstream: NV_ENC_OUTPUT_PTR,
    completion_event: *mut c_void,
    buffer_fmt: u32,
    reserved: [u32; 64],
}

/// `NV_ENC_CREATE_BITSTREAM_BUFFER`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncCreateBitstreamBuffer {
    version: u32,
    bit_stream_buffer: NV_ENC_OUTPUT_PTR,
    reserved: [u32; 64],
}

/// `NV_ENC_LOCK_BITSTREAM`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncLockBitstream {
    version: u32,
    output_bitstream: NV_ENC_OUTPUT_PTR,
    bitstream_buffer: *mut c_void,
    bitstream_size: u32,
    bitstream_data_ptr: *mut c_void,
    do_not_wait: u32,
    output_time_stamp: u64,
    picture_type: u32,
    reserved: [u32; 64],
}

// ---------------------------------------------------------------------------
// DLL singleton
// ---------------------------------------------------------------------------

struct NvencDll {
    _lib: Library,
    functions: Box<NvEncodeApiFunctionList>,
}

unsafe impl Send for NvencDll {}
unsafe impl Sync for NvencDll {}

static NVENC: OnceLock<Result<NvencDll, String>> = OnceLock::new();

/// Load `nvEncodeAPI64.dll` and fetch the function pointer table. Returns the
/// same `Result` for every subsequent call (so a missing DLL surfaces once).
fn load() -> &'static Result<NvencDll, String> {
    NVENC.get_or_init(|| {
        unsafe {
            let lib = Library::new("nvEncodeAPI64.dll")
                .map_err(|e| format!("loading nvEncodeAPI64.dll: {e}"))?;

            let create: Symbol<NvEncodeApiCreateInstanceFn> = lib
                .get(b"NvEncodeAPICreateInstance\0")
                .map_err(|e| format!("finding NvEncodeAPICreateInstance export: {e}"))?;

            // The function list version must match NVENCAPI_VERSION so the
            // driver fills the right slots.
            // Safety: NVENC only reads/writes the slots it knows about; every
            // pointer-sized slot is 0 (NULL) on input, and the driver fills
            // in what it supports. Fn pointers are not Copy, so we build the
            // struct via MaybeUninit instead of zeroed().
            let mut list: Box<NvEncodeApiFunctionList> = unsafe {
                let mut b: Box<core::mem::MaybeUninit<NvEncodeApiFunctionList>> =
                    Box::new(core::mem::MaybeUninit::zeroed());
                b.as_mut_ptr().write(core::mem::zeroed());
                Box::from_raw(Box::into_raw(b) as *mut NvEncodeApiFunctionList)
            };
            list.version = NV_ENCODE_API_FUNCTION_LIST_VER;
            let status = create(&mut *list);
            if status != NV_ENC_SUCCESS {
                return Err(format!(
                    "NvEncodeAPICreateInstance failed (status=0x{status:x}); \
                     make sure the NVIDIA driver is installed and this process \
                     is running on the NVIDIA GPU"
                ));
            }

            Ok(NvencDll { _lib: lib, functions: list })
        }
    })
}

fn status_label(status: u32) -> &'static str {
    match status {
        NV_ENC_SUCCESS => "NV_ENC_SUCCESS",
        NV_ENC_ERR_NO_ENCODE_DEVICE => "NV_ENC_ERR_NO_ENCODE_DEVICE",
        NV_ENC_ERR_UNSUPPORTED_DEVICE => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
        NV_ENC_ERR_INVALID_ENCODERDEVICE => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
        NV_ENC_ERR_INVALID_DEVICE => "NV_ENC_ERR_INVALID_DEVICE",
        NV_ENC_ERR_DEVICE_NOT_EXIST => "NV_ENC_ERR_DEVICE_NOT_EXIST",
        NV_ENC_ERR_INVALID_PTR => "NV_ENC_ERR_INVALID_PTR",
        NV_ENC_ERR_INVALID_PARAM => "NV_ENC_ERR_INVALID_PARAM",
        NV_ENC_ERR_OUT_OF_MEMORY => "NV_ENC_ERR_OUT_OF_MEMORY",
        NV_ENC_ERR_UNSUPPORTED_PARAM => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        NV_ENC_ERR_INVALID_VERSION => "NV_ENC_ERR_INVALID_VERSION",
        NV_ENC_ERR_INVALID_CALL => "NV_ENC_ERR_INVALID_CALL",
        _ => "unknown NVENC status",
    }
}

fn nvenc_err(status: u32, what: &str) -> anyhow::Error {
    anyhow!("NVENC {what} failed: {} (0x{:x})", status_label(status), status)
}

// ---------------------------------------------------------------------------
// Public encoder type
// ---------------------------------------------------------------------------

/// A live NVENC encoder session.
pub struct NvencEncoder {
    functions: &'static NvEncodeApiFunctionList,
    session: NV_ENC_PTR,
    input_buffer: NV_ENC_INPUT_PTR,
    bitstream_buffer: NV_ENC_OUTPUT_PTR,
    width: u32,
    height: u32,
    codec: Codec,
    /// NV12 frame size: width * height * 3 / 2.
    nv12_len: usize,
    /// Bumped per encoded frame; serves as `inputTimeStamp`.
    frame_index: u64,
}

impl NvencEncoder {
    /// Create a new NVENC encoder session. `bitrate_bps` is the target CBR
    /// average bit rate in bits per second.
    pub fn new(width: u32, height: u32, fps: u32, bitrate_bps: u32, codec: Codec) -> Result<Self> {
        // `load()` returns `&'static Result<NvencDll, String>` because the
        // OnceLock is 'static, so a successful borrow is a 'static reference
        // into the dll's function table — no leak, no copy.
        let dll: &'static NvencDll = match load() {
            Ok(d) => d,
            Err(e) => anyhow::bail!("NVENC not available: {e}"),
        };
        let functions: &'static NvEncodeApiFunctionList = &dll.functions;

        // Even dimensions are required for 4:2:0.
        let width = (width & !1).max(2);
        let height = (height & !1).max(2);
        let fps = fps.max(1);
        let bitrate_bps = bitrate_bps.max(500_000);

        let encode_guid = match codec {
            Codec::H264 => NV_ENC_CODEC_H264_GUID,
            Codec::H265 => NV_ENC_CODEC_HEVC_GUID,
            Codec::Av1 => NV_ENC_CODEC_AV1_GUID,
        };

        unsafe {
            // 1. Open encode session.
            let mut session_params = NvEncOpenEncodeSessionExParams {
                version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
                device_type: NV_ENC_DEVICE_TYPE_DIRECTX,
                device: std::ptr::null_mut(),
                reserved1: std::mem::zeroed(),
                api_version: NVENCAPI_VERSION,
                reserved2: std::mem::zeroed(),
            };
            let mut session: NV_ENC_PTR = std::ptr::null_mut();
            let status = (functions.nv_enc_open_session_ex)(&mut session_params, &mut session);
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncOpenEncodeSessionEx"));
            }

            let mut enc = NvencEncoder {
                functions,
                session,
                input_buffer: std::ptr::null_mut(),
                bitstream_buffer: std::ptr::null_mut(),
                width,
                height,
                codec,
                nv12_len: (width * height * 3 / 2) as usize,
                frame_index: 0,
            };

            // 2. Fetch the P1 preset config (fastest, like Sunshine).
            let mut preset: NvEncPresetConfig = std::mem::zeroed();
            preset.version = NV_ENC_PRESET_CONFIG_VER;
            preset.preset_cfg.version = NV_ENC_CONFIG_VER;
            let status = (functions.nv_enc_get_encode_preset_config_ex)(
                session,
                encode_guid,
                NV_ENC_PRESET_P1_GUID,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                &mut preset,
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncGetEncodePresetConfigEx"));
            }

            // 3. Override the preset with our low-latency, CBR, no-B-frame
            //    settings (mirrors Sunshine's configure_rate_control).
            preset.preset_cfg.profile_guid = NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID;
            preset.preset_cfg.gop_length = NVENC_INFINITE_GOPLENGTH;
            preset.preset_cfg.frame_interval_p = 1; // no B-frames
            preset.preset_cfg.rc_params.rate_control_mode = NV_ENC_PARAMS_RC_CBR;
            preset.preset_cfg.rc_params.zero_reorder_delay = 1;
            preset.preset_cfg.rc_params.enable_lookahead = 0;
            preset.preset_cfg.rc_params.average_bit_rate = bitrate_bps;
            preset.preset_cfg.rc_params.max_bit_rate = bitrate_bps;
            preset.preset_cfg.rc_params.low_delay_keyframe_scale = 1;

            // AV1-specific: repeatSeqHdr=1, idrPeriod=infinite. The AV1
            // config sits inside the codec_specific union tail; poke the
            // known offsets from nvEncodeAPI.h (SDK 12 layout).
            if codec == Codec::Av1 {
                let av1 = preset.preset_cfg.codec_specific.as_mut_ptr() as *mut u32;
                std::ptr::write(av1, 1); // repeatSeqHdr
                std::ptr::write(av1.add(1), NVENC_INFINITE_GOPLENGTH); // idrPeriod
            }

            // 4. Initialize the encoder.
            let mut init = NvEncInitializeParams {
                version: NV_ENC_INITIALIZE_PARAMS_VER,
                encode_guid,
                preset_guid: NV_ENC_PRESET_P1_GUID,
                preset_cfg: std::ptr::null_mut(),
                encode_width: width,
                encode_height: height,
                dar_width: width,
                dar_height: height,
                frame_rate_num: fps,
                frame_rate_den: 1,
                report_slice_headers: 0,
                enable_picture_type_decision: 1,
                enable_intra_refresh: 0,
                enable_temporal_layering: 0,
                enable_async: 0,
                enable_weighted_prediction: 0,
                enable_dyn_res_change: 0,
                reserved1: std::mem::zeroed(),
                encode_config: &mut preset.preset_cfg as *mut NvEncConfig,
                tuning_info: NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                reserved: std::mem::zeroed(),
            };
            let status = (functions.nv_enc_initialize_encoder)(session, &mut init);
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncInitializeEncoder"));
            }

            // 5. Create input buffer (NV12, device-side).
            let mut create_in: NvEncCreateInputBuffer = std::mem::zeroed();
            create_in.version = NV_ENC_CREATE_INPUT_BUFFER_VER;
            create_in.width = width;
            create_in.height = height;
            create_in.buffer_format = NV_ENC_BUFFER_FORMAT_NV12;
            let status = (functions.nv_enc_create_input_buffer)(session, &mut create_in);
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncCreateInputBuffer"));
            }
            enc.input_buffer = create_in.output;

            // 6. Create output bitstream buffer.
            let mut create_out: NvEncCreateBitstreamBuffer = std::mem::zeroed();
            create_out.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            let status = (functions.nv_enc_create_bitstream_buffer)(session, &mut create_out);
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncCreateBitstreamBuffer"));
            }
            enc.bitstream_buffer = create_out.bit_stream_buffer;

            log::info!(
                "NVENC encoder ready: {} {}x{}@{} {} bps",
                enc.name(),
                width,
                height,
                fps,
                bitrate_bps
            );
            Ok(enc)
        }
    }

    /// Encode one NV12 frame. `nv12_data` must be `width * height * 3 / 2`
    /// bytes (Y plane then interleaved UV). When `force_keyframe` is true
    /// the frame is encoded as an IDR — this is the whole point of going
    /// direct to NVENC: the AV1 MFT silently ignored this flag.
    pub fn encode(&mut self, nv12_data: &[u8], force_keyframe: bool) -> Result<Vec<u8>> {
        anyhow::ensure!(
            nv12_data.len() == self.nv12_len,
            "NV12 input size mismatch: expected {} bytes ({}x{}), got {}",
            self.nv12_len,
            self.width,
            self.height,
            nv12_data.len()
        );

        unsafe {
            // 1. Lock the input buffer and copy NV12 into it.
            let mut lock_in: NvEncLockInputBuffer = std::mem::zeroed();
            lock_in.version = NV_ENC_LOCK_INPUT_BUFFER_VER;
            lock_in.input_buffer = self.input_buffer;
            let status = (self.functions.nv_enc_lock_input_buffer)(self.session, &mut lock_in);
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncLockInputBuffer"));
            }

            let pitch = lock_in.pitch as usize;
            let y_size = (self.width * self.height) as usize;
            let dst = lock_in.buffer_data_ptr as *mut u8;
            // Y plane.
            for row in 0..self.height as usize {
                let src_off = row * self.width as usize;
                let dst_off = row * pitch;
                std::ptr::copy_nonoverlapping(
                    nv12_data.as_ptr().add(src_off),
                    dst.add(dst_off),
                    self.width as usize,
                );
            }
            // UV plane (half height, width bytes per row = width/2 * 2).
            let uv_rows = self.height as usize / 2;
            let uv_src = nv12_data.as_ptr().add(y_size);
            let uv_dst = dst.add(self.height as usize * pitch);
            let uv_row_bytes = self.width as usize; // NV12 UV is interleaved: width bytes per row
            for row in 0..uv_rows {
                std::ptr::copy_nonoverlapping(
                    uv_src.add(row * uv_row_bytes),
                    uv_dst.add(row * pitch),
                    uv_row_bytes,
                );
            }

            let status = (self.functions.nv_enc_unlock_input_buffer)(
                self.session,
                self.input_buffer,
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncUnlockInputBuffer"));
            }

            // 2. Submit the frame for encoding.
            let mut pic: NvEncPicParams = std::mem::zeroed();
            pic.version = NV_ENC_PIC_PARAMS_VER;
            pic.input_width = self.width;
            pic.input_height = self.height;
            pic.input_pitch = pitch as u32;
            pic.input_time_stamp = self.frame_index;
            pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
            pic.encode_pic_flags = if force_keyframe { NV_ENC_PIC_FLAG_FORCEIDR } else { 0 };
            pic.input_buffer = self.input_buffer;
            pic.output_bitstream = self.bitstream_buffer;
            pic.buffer_fmt = NV_ENC_BUFFER_FORMAT_NV12;
            let status = (self.functions.nv_enc_encode_picture)(self.session, &mut pic);
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncEncodePicture"));
            }
            self.frame_index = self.frame_index.wrapping_add(1);

            // 3. Lock the output bitstream and copy it out.
            let mut lock_out: NvEncLockBitstream = std::mem::zeroed();
            lock_out.version = NV_ENC_LOCK_BITSTREAM_VER;
            lock_out.output_bitstream = self.bitstream_buffer;
            lock_out.do_not_wait = 0; // synchronous: block until ready
            let status = (self.functions.nv_enc_lock_bitstream)(self.session, &mut lock_out);
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncLockBitstream"));
            }

            let out_len = lock_out.bitstream_size as usize;
            let out = if out_len > 0 && !lock_out.bitstream_data_ptr.is_null() {
                std::slice::from_raw_parts(lock_out.bitstream_data_ptr as *const u8, out_len)
                    .to_vec()
            } else {
                Vec::new()
            };

            let status = (self.functions.nv_enc_unlock_bitstream)(
                self.session,
                self.bitstream_buffer,
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncUnlockBitstream"));
            }

            Ok(out)
        }
    }

    /// The codec this encoder was built with.
    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// `(width, height)` of the encoded stream.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Human-readable name used in logs / probe output.
    pub fn name(&self) -> String {
        match self.codec {
            Codec::H264 => "NVIDIA NVENC H.264".to_string(),
            Codec::H265 => "NVIDIA NVENC HEVC".to_string(),
            Codec::Av1 => "NVIDIA NVENC AV1".to_string(),
        }
    }

    /// Release every NVENC resource. Called from `Drop`; also safe to call
    /// explicitly (idempotent-ish: pointers are nulled).
    fn destroy(&mut self) {
        unsafe {
            if !self.bitstream_buffer.is_null() {
                let _ = (self.functions.nv_enc_destroy_bitstream_buffer)(
                    self.session,
                    self.bitstream_buffer,
                );
                self.bitstream_buffer = std::ptr::null_mut();
            }
            if !self.input_buffer.is_null() {
                let _ = (self.functions.nv_enc_destroy_input_buffer)(
                    self.session,
                    self.input_buffer,
                );
                self.input_buffer = std::ptr::null_mut();
            }
            if !self.session.is_null() {
                let _ = (self.functions.nv_enc_destroy_encoder)(self.session);
                let _ = (self.functions.nv_enc_close_encode_session)(self.session);
                self.session = std::ptr::null_mut();
            }
        }
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// True when `nvEncodeAPI64.dll` can be loaded and the driver answers. Useful
/// for the GUI to decide whether to offer NVENC as an option.
pub fn available() -> bool {
    // NVENC FFI 仍是实验性的：结构体布局还没和官方头文件逐字段对齐，
    // 真机调用 nvEncOpenEncodeSessionEx 会踩内存段错误。
    // 必须显式 SMON_NVENC=1 才启用。
    if std::env::var_os("SMON_NVENC").is_none() {
        return false;
    }
    load().is_ok()
}
