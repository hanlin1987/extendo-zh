//! NVIDIA NVENC SDK FFI bindings, loaded at runtime from `nvEncodeAPI64.dll`.
//!
//! Bypasses the Media Foundation MFT layer (which ignores `force-keyframe` on
//! the AV1 MFT) and talks to the driver directly, like Sunshine does. The
//! encoder produces AV1 / HEVC / H.264 bitstreams from NV12 input frames.
//!
//! ABI target: Video Codec SDK 12.0 (`nvEncodeAPI.h`). All `#[repr(C)]`
//! layouts, struct versions and enum values below are taken verbatim from
//! that header. Size/offset assertions at the bottom of the type block guard
//! against accidental drift.
//!
//! All calls are `unsafe` FFI into the NVENC driver; session lifecycle is
//! owned by [`NvencEncoder`] and released on `Drop`.
#![cfg(windows)]
#![allow(non_camel_case_types)]
#![allow(dead_code)]

use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use libloading::{Library, Symbol};
use windows::core::{GUID, Interface};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::hw_encoder::Codec;

// On x86_64-pc-windows-gnu there is only one calling convention; `extern
// "system"` resolves to stdcall on 32-bit and the native win64 convention
// on 64-bit — matching NVENC's `__stdcall` exports.

// ---------------------------------------------------------------------------
// NVENC API version & struct version constants (nvEncodeAPI.h SDK 12.0)
// ---------------------------------------------------------------------------

const NVENCAPI_MAJOR_VERSION: u32 = 12;
const NVENCAPI_MINOR_VERSION: u32 = 0;

/// `NVENCAPI_VERSION (major | (minor << 24))` — NOT `(major << 4) | minor`.
const NVENCAPI_VERSION: u32 = NVENCAPI_MAJOR_VERSION | (NVENCAPI_MINOR_VERSION << 24);

/// `NVENCAPI_STRUCT_VERSION(ver)`.
const fn nvencapi_struct_version(ver: u32) -> u32 {
    NVENCAPI_VERSION | (ver << 16) | (0x7 << 28)
}

const NV_ENCODE_API_FUNCTION_LIST_VER: u32 = nvencapi_struct_version(2);
const NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER: u32 = nvencapi_struct_version(1);
const NV_ENC_INITIALIZE_PARAMS_VER: u32 = nvencapi_struct_version(5) | (1u32 << 31);
const NV_ENC_CONFIG_VER: u32 = nvencapi_struct_version(8) | (1u32 << 31);
const NV_ENC_PRESET_CONFIG_VER: u32 = nvencapi_struct_version(4) | (1u32 << 31);
const NV_ENC_RC_PARAMS_VER: u32 = nvencapi_struct_version(1);
const NV_ENC_CREATE_INPUT_BUFFER_VER: u32 = nvencapi_struct_version(1);
const NV_ENC_LOCK_INPUT_BUFFER_VER: u32 = nvencapi_struct_version(1);
const NV_ENC_PIC_PARAMS_VER: u32 = nvencapi_struct_version(6) | (1u32 << 31);
const NV_ENC_LOCK_BITSTREAM_VER: u32 = nvencapi_struct_version(2);
const NV_ENC_CREATE_BITSTREAM_BUFFER_VER: u32 = nvencapi_struct_version(1);
/// `NV_ENC_RECONFIGURE_PARAMS_VER` = struct version 1 with the top bit set.
const NV_ENC_RECONFIGURE_PARAMS_VER: u32 = nvencapi_struct_version(1) | (1u32 << 31);
/// Both resource structs are at version 4 in SDK 12.x.
const NV_ENC_REGISTER_RESOURCE_VER: u32 = nvencapi_struct_version(4);
const NV_ENC_MAP_INPUT_RESOURCE_VER: u32 = nvencapi_struct_version(4);

/// `NVENC_INFINITE_GOPLENGTH` in SDK 12.x is `0xffffffff`, not `0x7fffffff`.
const NVENC_INFINITE_GOPLENGTH: u32 = 0xffff_ffff;

// ---------------------------------------------------------------------------
// Status codes & enums (exact values from nvEncodeAPI.h)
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

/// `NV_ENC_BUFFER_FORMAT_NV12` is enum value 1 (not the NV12 fourcc).
const NV_ENC_BUFFER_FORMAT_NV12: u32 = 1;
/// `NV_ENC_DEVICE_TYPE_DIRECTX` is enum value 0 (a D3D11 device on Windows).
const NV_ENC_DEVICE_TYPE_DIRECTX: u32 = 0;
/// `NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX` is enum value 0 (a D3D11 texture).
const NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX: u32 = 0;
/// `NV_ENC_INPUT_IMAGE` is enum value 0 (registered surface is encode input).
const NV_ENC_BUFFER_USAGE_INPUT_IMAGE: u32 = 0;
/// `NV_ENC_PIC_STRUCT_FRAME` is enum value 1.
const NV_ENC_PIC_STRUCT_FRAME: u32 = 1;
/// `NV_ENC_PIC_FLAG_FORCEIDR` is bit 1.
const NV_ENC_PIC_FLAG_FORCEIDR: u32 = 0x2;
/// `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY` is enum value 3.
const NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY: u32 = 3;
/// `NV_ENC_PARAMS_RC_CBR` is enum value 2.
const NV_ENC_PARAMS_RC_CBR: u32 = 2;

// `NV_ENC_RC_PARAMS` bitfield word (offset 36).
const RC_ENABLE_LOOKAHEAD: u32 = 1 << 5;
const RC_ZERO_REORDER_DELAY: u32 = 1 << 9;
// `NV_ENC_CONFIG_AV1` bitfield word (offset 16).
const AV1_REPEAT_SEQ_HDR: u32 = 1 << 5;

// ---------------------------------------------------------------------------
// GUID constants (from nvEncodeAPI.h)
// ---------------------------------------------------------------------------

const NV_ENC_CODEC_H264_GUID: GUID = GUID::from_values(
    0x6BC82762,
    0x4E63,
    0x4CA4,
    [0xAA, 0x85, 0x1E, 0x50, 0xF3, 0x21, 0xF6, 0xBF],
);

const NV_ENC_CODEC_HEVC_GUID: GUID = GUID::from_values(
    0x790CDC88,
    0x4522,
    0x4D7B,
    [0x94, 0x25, 0xBD, 0xA9, 0x97, 0x5F, 0x76, 0x03],
);

const NV_ENC_CODEC_AV1_GUID: GUID = GUID::from_values(
    0x0A352289,
    0x0AA7,
    0x4759,
    [0x86, 0x2D, 0x5D, 0x15, 0xCD, 0x16, 0xD2, 0x54],
);

const NV_ENC_PRESET_P1_GUID: GUID = GUID::from_values(
    0xFC0A8D3E,
    0x45F8,
    0x4CF8,
    [0x80, 0xC7, 0x29, 0x88, 0x71, 0x59, 0x0E, 0xBF],
);

const NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID: GUID = GUID::from_values(
    0xBFD6F8E7,
    0x233C,
    0x4341,
    [0x8B, 0x3E, 0x48, 0x18, 0x52, 0x38, 0x03, 0xF4],
);

// ---------------------------------------------------------------------------
// Opaque NVENC types
// ---------------------------------------------------------------------------

type NV_ENC_INPUT_PTR = *mut c_void;
type NV_ENC_OUTPUT_PTR = *mut c_void;
type NV_ENC_PTR = *mut c_void;

// ---------------------------------------------------------------------------
// Function pointer types — signatures from nvEncodeAPI.h
// ---------------------------------------------------------------------------

type FnOpenSessionEx =
    unsafe extern "system" fn(*mut NvEncOpenEncodeSessionExParams, *mut NV_ENC_PTR) -> u32;
type FnGetEncodeGuidCount = unsafe extern "system" fn(NV_ENC_PTR, *mut u32) -> u32;
type FnGetEncodeGuids =
    unsafe extern "system" fn(NV_ENC_PTR, *mut GUID, u32, *mut u32) -> u32;
type FnGetPresetConfigEx = unsafe extern "system" fn(
    NV_ENC_PTR,
    GUID,
    GUID,
    u32,
    *mut NvEncPresetConfig,
) -> u32;
type FnInitializeEncoder = unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncInitializeParams) -> u32;
type FnCreateBitstreamBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncCreateBitstreamBuffer) -> u32;
type FnCreateInputBuffer =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncCreateInputBuffer) -> u32;
type FnDestroyInputBuffer = unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_INPUT_PTR) -> u32;
type FnDestroyBitstreamBuffer = unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_OUTPUT_PTR) -> u32;
type FnLockInputBuffer = unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncLockInputBuffer) -> u32;
type FnUnlockInputBuffer = unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_INPUT_PTR) -> u32;
type FnEncodePicture = unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncPicParams) -> u32;
type FnLockBitstream = unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncLockBitstream) -> u32;
type FnUnlockBitstream = unsafe extern "system" fn(NV_ENC_PTR, NV_ENC_OUTPUT_PTR) -> u32;
type FnDestroyEncoder = unsafe extern "system" fn(NV_ENC_PTR) -> u32;
type FnInvalidateRefFrames = unsafe extern "system" fn(NV_ENC_PTR, u64) -> u32;
type FnGetLastErrorString = unsafe extern "system" fn(NV_ENC_PTR) -> *const u8;
type FnReconfigureEncoder = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnRegisterResource =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncRegisterResource) -> u32;
type FnUnregisterResource = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;
type FnMapInputResource =
    unsafe extern "system" fn(NV_ENC_PTR, *mut NvEncMapInputResource) -> u32;
type FnUnmapInputResource = unsafe extern "system" fn(NV_ENC_PTR, *mut c_void) -> u32;

type NvEncodeApiCreateInstanceFn =
    unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> u32;

/// `NV_ENCODE_API_FUNCTION_LIST` — exact SDK 12.0 slot order.
///
/// Slots we don't call are kept as raw pointers: they are pointer-sized and
/// preserve the ABI without requiring a Rust signature for every SDK entry.
#[repr(C)]
struct NvEncodeApiFunctionList {
    version: u32,
    reserved: u32,

    // 0..9
    nv_enc_open_encode_session: Option<unsafe extern "system" fn(*mut c_void, u32, *mut NV_ENC_PTR) -> u32>,
    nv_enc_get_encode_guid_count: Option<FnGetEncodeGuidCount>,
    nv_enc_get_encode_profile_guid_count: *mut c_void,
    nv_enc_get_encode_profile_guids: *mut c_void,
    nv_enc_get_encode_guids: Option<FnGetEncodeGuids>,
    nv_enc_get_input_format_count: *mut c_void,
    nv_enc_get_input_formats: *mut c_void,
    nv_enc_get_encode_caps: *mut c_void,
    nv_enc_get_encode_preset_count: *mut c_void,
    nv_enc_get_encode_preset_guids: *mut c_void,
    // 10..19
    nv_enc_get_encode_preset_config: *mut c_void,
    nv_enc_initialize_encoder: Option<FnInitializeEncoder>,
    nv_enc_create_input_buffer: Option<FnCreateInputBuffer>,
    nv_enc_destroy_input_buffer: Option<FnDestroyInputBuffer>,
    nv_enc_create_bitstream_buffer: Option<FnCreateBitstreamBuffer>,
    nv_enc_destroy_bitstream_buffer: Option<FnDestroyBitstreamBuffer>,
    nv_enc_encode_picture: Option<FnEncodePicture>,
    nv_enc_lock_bitstream: Option<FnLockBitstream>,
    nv_enc_unlock_bitstream: Option<FnUnlockBitstream>,
    nv_enc_lock_input_buffer: Option<FnLockInputBuffer>,
    // 20..29
    nv_enc_unlock_input_buffer: Option<FnUnlockInputBuffer>,
    nv_enc_get_encode_stats: *mut c_void,
    nv_enc_get_sequence_params: *mut c_void,
    nv_enc_register_async_event: *mut c_void,
    nv_enc_unregister_async_event: *mut c_void,
    nv_enc_map_input_resource: Option<FnMapInputResource>,
    nv_enc_unmap_input_resource: Option<FnUnmapInputResource>,
    nv_enc_destroy_encoder: Option<FnDestroyEncoder>,
    nv_enc_invalidate_ref_frames: Option<FnInvalidateRefFrames>,
    nv_enc_open_encode_session_ex: Option<FnOpenSessionEx>,
    nv_enc_register_resource: Option<FnRegisterResource>,
    // 30..40
    nv_enc_unregister_resource: Option<FnUnregisterResource>,
    nv_enc_reconfigure_encoder: Option<FnReconfigureEncoder>,
    reserved1: *mut c_void,
    nv_enc_create_mv_buffer: *mut c_void,
    nv_enc_destroy_mv_buffer: *mut c_void,
    nv_enc_run_motion_estimation_only: *mut c_void,
    nv_enc_get_last_error_string: Option<FnGetLastErrorString>,
    nv_enc_set_io_cuda_streams: *mut c_void,
    nv_enc_get_encode_preset_config_ex: Option<FnGetPresetConfigEx>,
    nv_enc_get_sequence_param_ex: *mut c_void,
    reserved2: [*mut c_void; 277],
}

// ---------------------------------------------------------------------------
// #[repr(C)] structs — exact nvEncodeAPI.h SDK 12.0 layout
// ---------------------------------------------------------------------------

/// `NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS`
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncOpenEncodeSessionExParams {
    version: u32,
    device_type: u32,
    device: *mut c_void,
    reserved: *mut c_void,
    api_version: u32,
    reserved1: [u32; 253],
    reserved2: [*mut c_void; 64],
}

/// `NV_ENC_QP`
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
struct NvEncQp {
    qp_inter_p: u32,
    qp_inter_b: u32,
    qp_intra: u32,
}

/// `NV_ENC_RC_PARAMS` — 128 bytes in SDK 12.0.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncRcParams {
    version: u32,
    rate_control_mode: u32,
    const_qp: NvEncQp,
    average_bit_rate: u32,
    max_bit_rate: u32,
    vbv_buffer_size: u32,
    vbv_initial_delay: u32,
    /// Bitfield word: enableMinQP(0), enableMaxQP(1), enableInitialRCQP(2),
    /// enableAQ(3), reserved(4), enableLookahead(5), disableIadapt(6),
    /// disableBadapt(7), enableTemporalAQ(8), zeroReorderDelay(9),
    /// enableNonRefP(10), strictGOPTarget(11), aqStrength(12..15).
    flags: u32,
    min_qp: NvEncQp,
    max_qp: NvEncQp,
    initial_rc_qp: NvEncQp,
    temporallayer_idx_mask: u32,
    temporal_layer_qp: [u8; 8],
    target_quality: u8,
    target_quality_lsb: u8,
    lookahead_depth: u16,
    low_delay_key_frame_scale: u8,
    y_dc_qp_index_offset: i8,
    u_dc_qp_index_offset: i8,
    v_dc_qp_index_offset: i8,
    qp_map_mode: u32,
    multi_pass: u32,
    alpha_layer_bitrate_ratio: u32,
    cb_qp_index_offset: i8,
    cr_qp_index_offset: i8,
    reserved2: u16,
    reserved: [u32; 4],
}

impl Default for NvEncRcParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

impl NvEncRcParams {
    fn clear(&mut self, mask: u32) {
        self.flags &= !mask;
    }

    fn set(&mut self, mask: u32) {
        self.flags |= mask;
    }
}

/// `NV_ENC_CONFIG_AV1` — the codec-specific config we touch for AV1.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncConfigAv1 {
    level: u32,
    tier: u32,
    min_part_size: u32,
    max_part_size: u32,
    /// Bitfield word: outputAnnexBFormat(0), enableTimingInfo(1),
    /// enableDecoderModelInfo(2), enableFrameIdNumbers(3), disableSeqHdr(4),
    /// repeatSeqHdr(5), enableIntraRefresh(6), chromaFormatIDC(7..8),
    /// enableBitstreamPadding(9), enableCustomTileConfig(10),
    /// enableFilmGrainParams(11), inputPixelBitDepthMinus8(12..14),
    /// pixelBitDepthMinus8(15..17).
    flags: u32,
    idr_period: u32,
    intra_refresh_period: u32,
    intra_refresh_cnt: u32,
    max_num_ref_frames_in_dpb: u32,
    num_tile_columns: u32,
    num_tile_rows: u32,
    tile_widths: *mut u32,
    tile_heights: *mut u32,
    max_temporal_layers_minus1: u32,
    color_primaries: u32,
    transfer_characteristics: u32,
    matrix_coefficients: u32,
    color_range: u32,
    chroma_sample_position: u32,
    use_b_frames_as_ref: u32,
    film_grain_params: *mut c_void,
    num_fwd_refs: u32,
    num_bwd_refs: u32,
    reserved1: [u32; 235],
    reserved2: [*mut c_void; 62],
}

impl Default for NvEncConfigAv1 {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_CODEC_CONFIG` union. Force 8-byte alignment (the real union has
/// pointer members) and the exact 1792-byte size of `NV_ENC_CONFIG_H264`.
#[repr(C, align(8))]
#[derive(Clone, Copy)]
union NvEncCodecConfig {
    bytes: [u8; 1792],
    av1: NvEncConfigAv1,
}

impl Default for NvEncCodecConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_CONFIG` — 3584 bytes in SDK 12.0.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncConfig {
    version: u32,
    profile_guid: GUID,
    gop_length: u32,
    frame_interval_p: i32,
    mono_chrome_encoding: u32,
    frame_field_mode: u32,
    mv_precision: u32,
    rc_params: NvEncRcParams,
    encode_codec_config: NvEncCodecConfig,
    reserved: [u32; 278],
    reserved2: [*mut c_void; 64],
}

impl Default for NvEncConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_PRESET_CONFIG` — 5128 bytes in SDK 12.0.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncPresetConfig {
    version: u32,
    preset_cfg: NvEncConfig,
    reserved1: [u32; 255],
    reserved2: [*mut c_void; 64],
}

impl Default for NvEncPresetConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_INITIALIZE_PARAMS` — 1808 bytes in SDK 12.0.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncInitializeParams {
    version: u32,
    encode_guid: GUID,
    preset_guid: GUID,
    encode_width: u32,
    encode_height: u32,
    dar_width: u32,
    dar_height: u32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    enable_encode_async: u32,
    enable_ptd: u32,
    /// Bitfield word: reportSliceOffsets(0), enableSubFrameWrite(1),
    /// enableExternalMEHints(2), enableMEOnlyMode(3),
    /// enableWeightedPrediction(4), enableOutputInVidmem(5).
    flags: u32,
    priv_data_size: u32,
    priv_data: *mut c_void,
    encode_config: *mut NvEncConfig,
    max_encode_width: u32,
    max_encode_height: u32,
    /// Two `NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE` (4 x u32) entries.
    max_me_hint_counts_per_block: [u32; 8],
    tuning_info: u32,
    buffer_format: u32,
    reserved: [u32; 287],
    reserved2: [*mut c_void; 64],
}

impl Default for NvEncInitializeParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_RECONFIGURE_PARAMS` — 1824 bytes in SDK 12.0.
/// `reInitEncodeParams` is an inline value (not a pointer) at offset 8.
#[repr(C)]
#[derive(Clone, Copy)]
struct NvEncReconfigureParams {
    version: u32,
    re_init: NvEncInitializeParams,
    /// bit0 = resetEncoder, bit1 = forceIDR, bits 2..31 reserved.
    flags: u32,
    _pad: u32,
}

impl Default for NvEncReconfigureParams {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

/// `NV_ENC_CREATE_INPUT_BUFFER` — 776 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncCreateInputBuffer {
    version: u32,
    width: u32,
    height: u32,
    memory_heap: u32,
    buffer_format: u32,
    reserved: u32,
    input_buffer: NV_ENC_INPUT_PTR,
    p_sys_mem_buffer: *mut c_void,
    reserved1: [u32; 57],
    reserved2: [*mut c_void; 63],
}

/// `NV_ENC_LOCK_INPUT_BUFFER` — 1544 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncLockInputBuffer {
    version: u32,
    /// doNotWait is bit 0; all other bits reserved.
    flags: u32,
    input_buffer: NV_ENC_INPUT_PTR,
    buffer_data_ptr: *mut c_void,
    pitch: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 64],
}

/// `NV_ENC_CODEC_PIC_PARAMS` union — 1552 bytes, 8-byte aligned.
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
struct NvEncCodecPicParams {
    bytes: [u8; 1552],
}

/// `NV_ENC_PIC_PARAMS` — 3360 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncPicParams {
    version: u32,
    input_width: u32,
    input_height: u32,
    input_pitch: u32,
    encode_pic_flags: u32,
    frame_idx: u32,
    input_time_stamp: u64,
    input_duration: u64,
    input_buffer: NV_ENC_INPUT_PTR,
    output_bitstream: NV_ENC_OUTPUT_PTR,
    completion_event: *mut c_void,
    buffer_fmt: u32,
    picture_struct: u32,
    picture_type: u32,
    codec_pic_params: NvEncCodecPicParams,
    /// Two `NVENC_EXTERNAL_ME_HINT_COUNTS_PER_BLOCKTYPE` (4 x u32) entries.
    me_hint_counts_per_block: [u32; 8],
    me_external_hints: *mut c_void,
    reserved1: [u32; 6],
    reserved2: [*mut c_void; 2],
    qp_delta_map: *mut i8,
    qp_delta_map_size: u32,
    reserved_bit_fields: u32,
    me_hint_ref_pic_dist: [u16; 2],
    alpha_buffer: NV_ENC_INPUT_PTR,
    me_external_sb_hints: *mut c_void,
    me_sb_hints_count: u32,
    reserved3: [u32; 285],
    reserved4: [*mut c_void; 58],
}

/// `NV_ENC_CREATE_BITSTREAM_BUFFER` — 776 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncCreateBitstreamBuffer {
    version: u32,
    size: u32,
    memory_heap: u32,
    reserved: u32,
    bitstream_buffer: NV_ENC_OUTPUT_PTR,
    bitstream_buffer_ptr: *mut c_void,
    reserved1: [u32; 58],
    reserved2: [*mut c_void; 64],
}

/// `NV_ENC_LOCK_BITSTREAM` — 1544 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncLockBitstream {
    version: u32,
    /// doNotWait(0), ltrFrame(1), getRCStats(2).
    flags: u32,
    output_bitstream: NV_ENC_OUTPUT_PTR,
    slice_offsets: *mut u32,
    frame_idx: u32,
    hw_encode_status: u32,
    num_slices: u32,
    bitstream_size_in_bytes: u32,
    output_time_stamp: u64,
    output_duration: u64,
    bitstream_buffer_ptr: *mut c_void,
    picture_type: u32,
    picture_struct: u32,
    frame_avg_qp: u32,
    frame_satd: u32,
    ltr_frame_idx: u32,
    ltr_frame_bitmap: u32,
    temporal_id: u32,
    reserved: [u32; 12],
    intra_mb_count: u32,
    inter_mb_count: u32,
    average_mvx: i32,
    average_mvy: i32,
    alpha_layer_size_in_bytes: u32,
    reserved1: [u32; 218],
    reserved2: [*mut c_void; 64],
}

/// `NV_ENC_REGISTER_RESOURCE` — 1536 bytes.
///
/// Lets NVENC consume a D3D11 texture directly instead of a locked system
/// buffer, which is what removes the CPU conversion from the hot path.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncRegisterResource {
    version: u32,
    resource_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    sub_resource_index: u32,
    resource_to_register: *mut c_void,
    registered_resource: *mut c_void,
    buffer_format: u32,
    buffer_usage: u32,
    input_fence_point: *mut c_void,
    reserved1: [u32; 247],
    reserved2: [*mut c_void; 61],
}

/// `NV_ENC_MAP_INPUT_RESOURCE` — 1544 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NvEncMapInputResource {
    version: u32,
    sub_resource_index: u32,
    input_resource: *mut c_void,
    registered_resource: *mut c_void,
    mapped_resource: *mut c_void,
    mapped_buffer_fmt: u32,
    reserved1: [u32; 251],
    reserved2: [*mut c_void; 63],
}

// ---------------------------------------------------------------------------
// ABI assertions — sizes and offsets verified against nvEncodeAPI.h SDK 12.0.
// ---------------------------------------------------------------------------

const _: [(); 1] = [(); (size_of::<GUID>() == 16) as usize];
const _: [(); 1] = [(); (size_of::<NvEncOpenEncodeSessionExParams>() == 1552) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncOpenEncodeSessionExParams, api_version) == 24) as usize];
const _: [(); 1] = [(); (size_of::<NvEncRcParams>() == 128) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncRcParams, flags) == 36) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncRcParams, low_delay_key_frame_scale) == 92) as usize];
const _: [(); 1] = [(); (size_of::<NvEncConfigAv1>() == 1552) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncConfigAv1, idr_period) == 20) as usize];
const _: [(); 1] = [(); (size_of::<NvEncCodecConfig>() == 1792) as usize];
const _: [(); 1] = [(); (size_of::<NvEncConfig>() == 3584) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncConfig, rc_params) == 40) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncConfig, encode_codec_config) == 168) as usize];
const _: [(); 1] = [(); (size_of::<NvEncPresetConfig>() == 5128) as usize];
const _: [(); 1] = [(); (size_of::<NvEncInitializeParams>() == 1808) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncInitializeParams, encode_config) == 88) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncInitializeParams, tuning_info) == 136) as usize];
const _: [(); 1] = [(); (size_of::<NvEncReconfigureParams>() == 1824) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncReconfigureParams, re_init) == 8) as usize];
const _: [(); 1] = [(); (size_of::<NvEncCreateInputBuffer>() == 776) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncCreateInputBuffer, input_buffer) == 24) as usize];
const _: [(); 1] = [(); (size_of::<NvEncLockInputBuffer>() == 1544) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncLockInputBuffer, buffer_data_ptr) == 16) as usize];
const _: [(); 1] = [(); (size_of::<NvEncPicParams>() == 3360) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncPicParams, input_time_stamp) == 24) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncPicParams, input_buffer) == 40) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncPicParams, buffer_fmt) == 64) as usize];
const _: [(); 1] = [(); (size_of::<NvEncCreateBitstreamBuffer>() == 776) as usize];
const _: [(); 1] = [(); (size_of::<NvEncLockBitstream>() == 1544) as usize];
const _: [(); 1] = [(); (size_of::<NvEncRegisterResource>() == 1536) as usize];
const _: [(); 1] = [(); (size_of::<NvEncMapInputResource>() == 1544) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncLockBitstream, bitstream_size_in_bytes) == 36) as usize];
const _: [(); 1] = [(); (offset_of!(NvEncLockBitstream, bitstream_buffer_ptr) == 56) as usize];
const _: [(); 1] = [(); (size_of::<NvEncodeApiFunctionList>() == 2552) as usize];
const _: [(); 1] =
    [(); (offset_of!(NvEncodeApiFunctionList, nv_enc_open_encode_session_ex) == 240) as usize];
const _: [(); 1] =
    [(); (offset_of!(NvEncodeApiFunctionList, nv_enc_get_encode_preset_config_ex) == 320) as usize];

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

fn load() -> &'static Result<NvencDll, String> {
    NVENC.get_or_init(|| {
        unsafe {
            let lib = Library::new("nvEncodeAPI64.dll")
                .map_err(|e| format!("loading nvEncodeAPI64.dll: {e}"))?;
            let create: Symbol<NvEncodeApiCreateInstanceFn> = lib
                .get(b"NvEncodeAPICreateInstance\0")
                .map_err(|e| format!("finding NvEncodeAPICreateInstance export: {e}"))?;

            let mut list: Box<NvEncodeApiFunctionList> = Box::new(std::mem::zeroed());
            list.version = NV_ENCODE_API_FUNCTION_LIST_VER;
            let status = create(&mut *list);
            if status != NV_ENC_SUCCESS {
                return Err(format!(
                    "NvEncodeAPICreateInstance failed (status=0x{status:x}); \
                     make sure the NVIDIA driver is installed and this process \
                     is running on the NVIDIA GPU"
                ));
            }

            Ok(NvencDll {
                _lib: lib,
                functions: list,
            })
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

macro_rules! nvenc_call {
    ($field:expr, $($arg:expr),* $(,)?) => {{
        let f = $field.ok_or_else(|| anyhow!("NVENC function {} is NULL", stringify!($field)))?;
        f($($arg),*)
    }};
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
    /// Keeps the D3D11 device passed to `nvEncOpenEncodeSessionEx` alive.
    _device: ID3D11Device,
    /// Immediate context of `_device`; the GPU conversion path uploads and
    /// blits through it.
    context: ID3D11DeviceContext,
    /// NV12 texture registered with NVENC. Present only when the GPU colour
    /// conversion path initialised; the CPU path below stays as the fallback.
    input_texture: Option<ID3D11Texture2D>,
    registered_input: NV_ENC_PTR,
    gpu: Option<crate::gpu_convert::GpuConverter>,
    /// The capture device this session runs on, when it was handed one. Frames
    /// carrying a texture from a different device cannot be encoded without a
    /// copy, and are treated as CPU frames.
    shared_device: Option<std::sync::Arc<crate::backend::GpuDevice>>,
    /// The arrow composite is verified once per session, on the first frame
    /// that needs it (see `gpu_convert::GpuConverter::verify_cursor`).
    cursor_verified: bool,
    width: u32,
    height: u32,
    codec: Codec,
    nv12_len: usize,
    frame_index: u64,
    /// Owned config so `nvEncReconfigureEncoder` can receive a stable
    /// `encodeConfig` pointer for live bitrate changes (FFmpeg keeps the same).
    config: Box<NvEncConfig>,
    fps: u32,
    /// Reusable scratch buffers for the BGRA->NV12 path. A session encodes
    /// thousands of frames; without these, every frame allocates a cropped
    /// copy (if dimensions are odd) plus a fresh `width*height*3/2` NV12
    /// buffer — pure churn next to the actual hardware encode.
    crop_scratch: Vec<u8>,
    nv12_scratch: Vec<u8>,
}

impl NvencEncoder {
    /// Create a new NVENC encoder session. `bitrate_bps` is the target CBR
    /// average bit rate in bits per second.
    ///
    /// `device` is the D3D11 device the capture backend runs on. Passing it in
    /// is what allows a captured texture to be encoded without leaving VRAM;
    /// `None` (the probe/diagnostic paths, or a non-texture capture) creates a
    /// private device just to satisfy `nvEncOpenEncodeSessionEx`.
    pub fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: Codec,
        shared_device: Option<std::sync::Arc<crate::backend::GpuDevice>>,
    ) -> Result<Self> {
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

        // NVENC needs a real device pointer even when input/output buffers are
        // NVENC-allocated system-memory buffers. When capture owns a device we
        // use that one, so the frames it hands over are usable as-is; otherwise
        // create a private device on the default hardware adapter (same pattern
        // as Sunshine / FFmpeg).
        let (device, context, shared_device) = match shared_device {
            Some(shared) => (
                shared.device.clone(),
                shared.context.clone(),
                Some(shared),
            ),
            None => unsafe {
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| anyhow!("NVENC: D3D11CreateDevice failed: {e}"))?;
                (
                    device.ok_or_else(|| anyhow!("NVENC: no D3D11 device"))?,
                    context.ok_or_else(|| anyhow!("NVENC: no D3D11 context"))?,
                    None,
                )
            },
        };
        let device_ptr = device.as_raw() as *mut c_void;

        unsafe {
            // 1. Open encode session.
            let mut session_params = NvEncOpenEncodeSessionExParams {
                version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
                device_type: NV_ENC_DEVICE_TYPE_DIRECTX,
                device: device_ptr,
                reserved: std::ptr::null_mut(),
                api_version: NVENCAPI_VERSION,
                reserved1: std::mem::zeroed(),
                reserved2: std::mem::zeroed(),
            };
            let mut session: NV_ENC_PTR = std::ptr::null_mut();
            let status = nvenc_call!(
                functions.nv_enc_open_encode_session_ex,
                &mut session_params,
                &mut session
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncOpenEncodeSessionEx"));
            }

            let mut enc = NvencEncoder {
                functions,
                session,
                input_buffer: std::ptr::null_mut(),
                bitstream_buffer: std::ptr::null_mut(),
                _device: device,
                context,
                input_texture: None,
                registered_input: std::ptr::null_mut(),
                gpu: None,
                shared_device,
                cursor_verified: false,
                width,
                height,
                codec,
                nv12_len: (width * height * 3 / 2) as usize,
                frame_index: 0,
                config: Box::new(NvEncConfig::default()),
                fps,
                crop_scratch: Vec::new(),
                nv12_scratch: vec![0u8; (width * height * 3 / 2) as usize],
            };

            // 2. Confirm the GPU actually exposes this codec GUID. Sunshine
            // does the same check; without it an unsupported codec only shows
            // up as a vague NV_ENC_ERR_INVALID_PARAM at the preset call.
            let mut guid_count = 0u32;
            let status = nvenc_call!(
                functions.nv_enc_get_encode_guid_count,
                session,
                &mut guid_count
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncGetEncodeGUIDCount"));
            }
            let mut guids = vec![GUID::from_values(0, 0, 0, [0; 8]); guid_count as usize];
            let mut returned = 0u32;
            let status = nvenc_call!(
                functions.nv_enc_get_encode_guids,
                session,
                guids.as_mut_ptr(),
                guid_count,
                &mut returned
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncGetEncodeGUIDs"));
            }
            if !guids.iter().any(|g| *g == encode_guid) {
                enc.destroy();
                anyhow::bail!("NVENC codec not supported by this GPU");
            }

            // 3. Fetch the P1 preset config (fastest, like Sunshine).
            let mut preset = NvEncPresetConfig {
                version: NV_ENC_PRESET_CONFIG_VER,
                preset_cfg: NvEncConfig {
                    version: NV_ENC_CONFIG_VER,
                    ..Default::default()
                },
                ..Default::default()
            };
            let status = nvenc_call!(
                functions.nv_enc_get_encode_preset_config_ex,
                session,
                encode_guid,
                NV_ENC_PRESET_P1_GUID,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                &mut preset
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncGetEncodePresetConfigEx"));
            }
            // 3. Override the preset with low-latency, CBR, zero-reorder-delay
            // settings (mirrors Sunshine's configure_rate_control).
            preset.preset_cfg.rc_params.version = NV_ENC_RC_PARAMS_VER;
            preset.preset_cfg.profile_guid = NV_ENC_CODEC_PROFILE_AUTOSELECT_GUID;
            preset.preset_cfg.gop_length = NVENC_INFINITE_GOPLENGTH;
            preset.preset_cfg.frame_interval_p = 1; // IPP, no B-frames
            preset.preset_cfg.rc_params.rate_control_mode = NV_ENC_PARAMS_RC_CBR;
            preset.preset_cfg.rc_params.clear(RC_ENABLE_LOOKAHEAD);
            preset.preset_cfg.rc_params.set(RC_ZERO_REORDER_DELAY);
            preset.preset_cfg.rc_params.average_bit_rate = bitrate_bps;
            preset.preset_cfg.rc_params.max_bit_rate = bitrate_bps;
            preset.preset_cfg.rc_params.low_delay_key_frame_scale = 1;
            preset.preset_cfg.rc_params.multi_pass = 0;

            if codec == Codec::Av1 {
                // `av1Config` is the first member of the codec config union.
                // repeatSeqHdr is bit 5 of the flag word at offset 16; idrPeriod
                // is the u32 at offset 20 (SDK 12.0 NV_ENC_CONFIG_AV1).
                let av1 = &mut preset.preset_cfg.encode_codec_config.av1;
                av1.flags |= AV1_REPEAT_SEQ_HDR;
                av1.idr_period = NVENC_INFINITE_GOPLENGTH;
            }

            // Move the fully tuned config into the encoder so the pointer we
            // hand to NVENC (and reuse on reconfigure) stays valid for the
            // lifetime of the session — the local `preset` dies at return.
            *enc.config = preset.preset_cfg;

            // 4. Initialize the encoder.
            let mut init = NvEncInitializeParams {
                version: NV_ENC_INITIALIZE_PARAMS_VER,
                encode_guid,
                preset_guid: NV_ENC_PRESET_P1_GUID,
                encode_width: width,
                encode_height: height,
                dar_width: width,
                dar_height: height,
                frame_rate_num: fps,
                frame_rate_den: 1,
                enable_encode_async: 0,
                enable_ptd: 1,
                flags: 0,
                priv_data_size: 0,
                priv_data: std::ptr::null_mut(),
                encode_config: enc.config.as_mut() as *mut NvEncConfig,
                max_encode_width: 0,
                max_encode_height: 0,
                max_me_hint_counts_per_block: std::mem::zeroed(),
                tuning_info: NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                buffer_format: NV_ENC_BUFFER_FORMAT_NV12,
                reserved: std::mem::zeroed(),
                reserved2: std::mem::zeroed(),
            };
            let status = nvenc_call!(
                functions.nv_enc_initialize_encoder,
                session,
                &mut init
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncInitializeEncoder"));
            }

            // 5. Create input buffer.
            let mut create_in: NvEncCreateInputBuffer = std::mem::zeroed();
            create_in.version = NV_ENC_CREATE_INPUT_BUFFER_VER;
            create_in.width = width;
            create_in.height = height;
            create_in.buffer_format = NV_ENC_BUFFER_FORMAT_NV12;
            let status = nvenc_call!(
                functions.nv_enc_create_input_buffer,
                session,
                &mut create_in
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncCreateInputBuffer"));
            }
            enc.input_buffer = create_in.input_buffer;

            // 5b. Register a GPU-side NV12 texture so the video processor can
            // write converted frames straight into encoder memory. Failure is
            // not fatal: `input_buffer` above keeps the CPU path working.
            if gpu_convert_enabled() {
                match enc.init_gpu_input() {
                    Ok(()) => log::info!(
                        "NVENC input: GPU colour conversion (BGRA->NV12 on the video processor, no CPU pass)"
                    ),
                    Err(e) => log::warn!(
                        "NVENC GPU colour conversion unavailable ({}); falling back to CPU conversion",
                        format!("{e:#}")
                    ),
                }
            }

            // 6. Create output bitstream buffer.
            let mut create_out: NvEncCreateBitstreamBuffer = std::mem::zeroed();
            create_out.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
            let status = nvenc_call!(
                functions.nv_enc_create_bitstream_buffer,
                session,
                &mut create_out
            );
            if status != NV_ENC_SUCCESS {
                enc.destroy();
                return Err(nvenc_err(status, "nvEncCreateBitstreamBuffer"));
            }
            enc.bitstream_buffer = create_out.bitstream_buffer;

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

    /// Encode one BGRA capture frame, converting to NV12 in place.
    ///
    /// This is the normal streaming path. Both the crop buffer (odd source
    /// dimensions) and the NV12 buffer are owned by the session and reused
    /// across frames, so no per-frame allocation happens on the hot path.
    /// `encode()` below stays available for callers that already have NV12
    /// (the `--enc-probe` diagnostic).
    pub fn encode_frame(
        &mut self,
        frame: &crate::backend::Frame,
        force_keyframe: bool,
    ) -> Result<Vec<u8>> {
        let src_w = frame.width as usize;
        let src_h = frame.height as usize;
        let even_w = src_w & !1;
        let even_h = src_h & !1;
        let (w, h) = (self.width as usize, self.height as usize);

        // GPU paths, best first: a texture straight from capture (the picture
        // never leaves VRAM), then the same converter fed by an upload for
        // frames that only have pixels. Both need the sizes to match exactly —
        // odd dimensions and scaled streams keep the CPU path, which owns the
        // cropping rules.
        if self.gpu.is_some() && src_w == w && src_h == h {
            let from_capture = frame.gpu.as_ref().filter(|g| {
                g.width as usize == w
                    && g.height as usize == h
                    && self
                        .shared_device
                        .as_ref()
                        .is_some_and(|d| std::sync::Arc::ptr_eq(d, &g.device))
            });
            let attempt = match from_capture {
                Some(g) => self.encode_gpu_texture(g, force_keyframe),
                None if !frame.bgra.is_empty() => self.encode_gpu(&frame.bgra, force_keyframe),
                // Texture-only frame and a texture this session cannot use
                // (a capture that was rebuilt on another device).
                None => Err(anyhow!("frame texture is on a different D3D11 device")),
            };
            match attempt {
                Ok(data) => return Ok(data),
                Err(e) => {
                    // One failure is enough: retrying every frame would turn a
                    // slow stream into a broken one.
                    log::warn!(
                        "NVENC GPU conversion failed ({}); using CPU conversion for this session",
                        format!("{e:#}")
                    );
                    self.gpu = None;
                }
            }
        }

        if frame.bgra.is_empty() {
            // The capture is handing over textures only, and this session has
            // no usable GPU path. Raising the flag makes the next frames carry
            // pixels too, so this costs a frame or two rather than the stream.
            if let Some(g) = &frame.gpu {
                g.need_pixels
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            return Ok(Vec::new());
        }

        // Fast path: source already matches the encoder exactly (including
        // even dimensions) — borrow the capture buffer, no copy at all.
        let bgra: &[u8] = if src_w == even_w
            && src_h == even_h
            && even_w == w
            && even_h == h
        {
            &frame.bgra
        } else {
            // Crop the odd last column/row into the session-owned scratch.
            self.crop_scratch.clear();
            self.crop_scratch.reserve(even_w * even_h * 4);
            for row in 0..even_h {
                let start = row * src_w * 4;
                self.crop_scratch
                    .extend_from_slice(&frame.bgra[start..start + even_w * 4]);
            }
            &self.crop_scratch
        };
        crate::encoder::bgra_to_nv12_into(bgra, w, h, &mut self.nv12_scratch);
        // Take the buffer out so `encode` can borrow `self` mutably; `take`
        // is a pointer swap (the empty Vec left behind owns no allocation),
        // and we put the buffer straight back after — still zero allocation.
        let nv12 = std::mem::take(&mut self.nv12_scratch);
        let result = self.encode(&nv12, force_keyframe);
        self.nv12_scratch = nv12;
        result
    }

    /// Convert on the video processor and encode straight from the registered
    /// texture — no CPU-side pixel work and no NV12 upload at all.
    fn encode_gpu(&mut self, bgra: &[u8], force_keyframe: bool) -> Result<Vec<u8>> {
        match self.gpu.as_ref() {
            Some(gpu) => gpu.convert(bgra)?,
            None => return Err(anyhow!("no GPU converter")),
        }
        self.encode_mapped(force_keyframe)
    }

    /// Same, but the source is the texture the capture backend just wrote —
    /// the frame never reaches system memory. `encode_frame` only calls this
    /// when the texture belongs to the device this session was built on.
    fn encode_gpu_texture(
        &mut self,
        frame: &crate::backend::GpuFrame,
        force_keyframe: bool,
    ) -> Result<Vec<u8>> {
        let first_cursor = frame.cursor.is_some() && !self.cursor_verified;
        {
            let gpu = self.gpu.as_ref().ok_or_else(|| anyhow!("no GPU converter"))?;
            if frame.cursor.is_some() && !gpu.cursor_supported() {
                return Err(anyhow!(
                    "this GPU cannot composite the pointer as a video-processor stream"
                ));
            }
            gpu.convert_texture(&frame.texture, frame.cursor.as_ref())?;
            if let Some(pointer) = frame.cursor.as_ref().filter(|_| first_cursor) {
                gpu.verify_cursor(pointer)?;
            }
        }
        if first_cursor {
            self.cursor_verified = true;
        }
        self.encode_mapped(force_keyframe)
    }

    /// Map the registered input texture and hand it to NVENC. Shared by both
    /// GPU paths: after the conversion the picture is already in the texture
    /// NVENC reads from, so only the mapping and submission are left.
    fn encode_mapped(&mut self, force_keyframe: bool) -> Result<Vec<u8>> {
        unsafe {
            let mut map: NvEncMapInputResource = std::mem::zeroed();
            map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
            map.registered_resource = self.registered_input;
            let status = nvenc_call!(
                self.functions.nv_enc_map_input_resource,
                self.session,
                &mut map
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncMapInputResource"));
            }

            let result = self.submit(map.mapped_resource, self.width, force_keyframe);

            let status = nvenc_call!(
                self.functions.nv_enc_unmap_input_resource,
                self.session,
                map.mapped_resource
            );
            if status != NV_ENC_SUCCESS {
                log::warn!(
                    "nvEncUnmapInputResource failed: {}",
                    nvenc_err(status, "nvEncUnmapInputResource")
                );
            }
            result
        }
    }

    /// Register an NV12 texture with NVENC and build a video processor that
    /// writes into it. After this succeeds the per-frame path has no CPU
    /// colour conversion left.
    fn init_gpu_input(&mut self) -> Result<()> {
        let texture = crate::gpu_convert::create_texture(
            &self._device,
            self.width,
            self.height,
            DXGI_FORMAT_NV12,
        )?;

        let mut reg: NvEncRegisterResource = unsafe { std::mem::zeroed() };
        reg.version = NV_ENC_REGISTER_RESOURCE_VER;
        reg.resource_type = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = self.width;
        reg.height = self.height;
        // Zero is correct for DX resources: NVENC reads the texture's own
        // description instead of a byte pitch.
        reg.pitch = 0;
        reg.sub_resource_index = 0;
        reg.resource_to_register = texture.as_raw() as *mut c_void;
        reg.buffer_format = NV_ENC_BUFFER_FORMAT_NV12;
        reg.buffer_usage = NV_ENC_BUFFER_USAGE_INPUT_IMAGE;

        let status = unsafe {
            nvenc_call!(
                self.functions.nv_enc_register_resource,
                self.session,
                &mut reg
            )
        };
        if status != NV_ENC_SUCCESS {
            return Err(nvenc_err(status, "nvEncRegisterResource"));
        }

        let gpu = crate::gpu_convert::GpuConverter::new(
            &self._device,
            &self.context,
            &texture,
            self.width,
            self.height,
            self.fps,
        )?;

        self.input_texture = Some(texture);
        self.registered_input = reg.registered_resource;
        self.gpu = Some(gpu);
        Ok(())
    }

    /// True when frames are converted on the GPU instead of the CPU.
    pub fn gpu_active(&self) -> bool {
        self.gpu.is_some()
    }

    /// Encode one NV12 frame. `nv12_data` must be `width * height * 3 / 2`
    /// bytes (Y plane then interleaved UV). When `force_keyframe` is true the
    /// frame is encoded as an IDR — this is why direct NVENC is preferred.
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
            let status = nvenc_call!(
                self.functions.nv_enc_lock_input_buffer,
                self.session,
                &mut lock_in
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncLockInputBuffer"));
            }

            let pitch = lock_in.pitch as usize;
            if pitch < self.width as usize {
                return Err(anyhow!(
                    "NVENC input pitch {} smaller than width {}",
                    pitch,
                    self.width
                ));
            }
            let y_size = (self.width * self.height) as usize;
            let dst = lock_in.buffer_data_ptr as *mut u8;
            if dst.is_null() {
                return Err(anyhow!("NVENC nvEncLockInputBuffer returned NULL data pointer"));
            }
            for row in 0..self.height as usize {
                std::ptr::copy_nonoverlapping(
                    nv12_data.as_ptr().add(row * self.width as usize),
                    dst.add(row * pitch),
                    self.width as usize,
                );
            }
            let uv_rows = self.height as usize / 2;
            let uv_src = nv12_data.as_ptr().add(y_size);
            let uv_dst = dst.add(self.height as usize * pitch);
            for row in 0..uv_rows {
                std::ptr::copy_nonoverlapping(
                    uv_src.add(row * self.width as usize),
                    uv_dst.add(row * pitch),
                    self.width as usize,
                );
            }

            let status = nvenc_call!(
                self.functions.nv_enc_unlock_input_buffer,
                self.session,
                self.input_buffer
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncUnlockInputBuffer"));
            }

            self.submit(self.input_buffer, pitch as u32, force_keyframe)
        }
    }

    /// Submit a frame that already sits in `input`, then read back the bitstream.
    ///
    /// `pitch` only matters for a locked system buffer; a registered D3D11
    /// texture ignores it. Splitting this out is what lets the GPU path feed
    /// NVENC without ever touching CPU memory.
    fn submit(&mut self, input: NV_ENC_PTR, pitch: u32, force_keyframe: bool) -> Result<Vec<u8>> {
        unsafe {
            let mut pic: NvEncPicParams = std::mem::zeroed();
            pic.version = NV_ENC_PIC_PARAMS_VER;
            pic.input_width = self.width;
            pic.input_height = self.height;
            pic.input_pitch = pitch;
            pic.encode_pic_flags = if force_keyframe {
                NV_ENC_PIC_FLAG_FORCEIDR
            } else {
                0
            };
            pic.frame_idx = self.frame_index as u32;
            pic.input_time_stamp = self.frame_index;
            pic.input_buffer = input;
            pic.output_bitstream = self.bitstream_buffer;
            pic.buffer_fmt = NV_ENC_BUFFER_FORMAT_NV12;
            pic.picture_struct = NV_ENC_PIC_STRUCT_FRAME;
            let status = nvenc_call!(self.functions.nv_enc_encode_picture, self.session, &mut pic);
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncEncodePicture"));
            }
            self.frame_index = self.frame_index.wrapping_add(1);

            // 3. Lock the output bitstream and copy it out.
            let mut lock_out: NvEncLockBitstream = std::mem::zeroed();
            lock_out.version = NV_ENC_LOCK_BITSTREAM_VER;
            lock_out.output_bitstream = self.bitstream_buffer;
            lock_out.flags = 0; // doNotWait = 0: block until ready
            let status = nvenc_call!(
                self.functions.nv_enc_lock_bitstream,
                self.session,
                &mut lock_out
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncLockBitstream"));
            }

            let out_len = lock_out.bitstream_size_in_bytes as usize;
            let out = if out_len > 0 && !lock_out.bitstream_buffer_ptr.is_null() {
                std::slice::from_raw_parts(lock_out.bitstream_buffer_ptr as *const u8, out_len)
                    .to_vec()
            } else {
                Vec::new()
            };

            let status = nvenc_call!(
                self.functions.nv_enc_unlock_bitstream,
                self.session,
                self.bitstream_buffer
            );
            if status != NV_ENC_SUCCESS {
                return Err(nvenc_err(status, "nvEncUnlockBitstream"));
            }

            Ok(out)
        }
    }

    /// Apply a live bitrate/fps change without tearing down the session.
    ///
    /// Mirrors FFmpeg's `reconfig_encoder()`: the driver needs a fresh
    /// `NV_ENC_RECONFIGURE_PARAMS` carrying the original init params plus an
    /// `encodeConfig` whose RC bitrate fields are updated. `resetEncoder` +
    /// `forceIDR` make the new rate take effect on the next frame cleanly.
    /// Returns false only if the driver rejects reconfiguration, so the
    /// caller can fall back to a full rebuild in that case.
    pub fn set_rate(&mut self, fps: u32, bitrate_bps: u32) -> bool {
        let f = match self.functions.nv_enc_reconfigure_encoder {
            Some(f) => f,
            None => return false,
        };
        let fps = fps.max(1);
        let bitrate = bitrate_bps.max(500_000);
        if self.fps == fps && self.config.rc_params.average_bit_rate == bitrate {
            return true; // already at the requested rate
        }

        let old_bitrate = self.config.rc_params.average_bit_rate;
        self.config.rc_params.average_bit_rate = bitrate;
        self.config.rc_params.max_bit_rate = bitrate;

        let mut re = NvEncReconfigureParams {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            flags: 0x3, // resetEncoder | forceIDR
            ..NvEncReconfigureParams::default()
        };
        re.re_init.version = NV_ENC_INITIALIZE_PARAMS_VER;
        re.re_init.encode_guid = match self.codec {
            Codec::H264 => NV_ENC_CODEC_H264_GUID,
            Codec::H265 => NV_ENC_CODEC_HEVC_GUID,
            Codec::Av1 => NV_ENC_CODEC_AV1_GUID,
        };
        re.re_init.preset_guid = NV_ENC_PRESET_P1_GUID;
        re.re_init.encode_width = self.width;
        re.re_init.encode_height = self.height;
        re.re_init.dar_width = self.width;
        re.re_init.dar_height = self.height;
        re.re_init.frame_rate_num = fps;
        re.re_init.frame_rate_den = 1;
        re.re_init.enable_ptd = 1;
        re.re_init.tuning_info = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        re.re_init.buffer_format = NV_ENC_BUFFER_FORMAT_NV12;
        re.re_init.encode_config = self.config.as_mut() as *mut NvEncConfig;

        let status = unsafe { f(self.session, &mut re as *mut _ as *mut c_void) };
        if status != NV_ENC_SUCCESS {
            log::warn!(
                "NVENC reconfigure to {bitrate} bps failed: {} (0x{:x})",
                status_label(status),
                status
            );
            // Roll back so a later set_rate retries with consistent state.
            self.config.rc_params.average_bit_rate = old_bitrate;
            self.config.rc_params.max_bit_rate = old_bitrate;
            return false;
        }
        self.fps = fps;
        true
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Human-readable name used in logs / probe output.
    pub fn name(&self) -> String {
        match self.codec {
            Codec::H264 => "NVIDIA NVENC H.264 Encoder".to_string(),
            Codec::H265 => "NVIDIA NVENC HEVC Encoder".to_string(),
            Codec::Av1 => "NVIDIA NVENC AV1 Encoder".to_string(),
        }
    }

    /// Release every NVENC resource. Called from `Drop`.
    fn destroy(&mut self) {
        unsafe {
            if !self.registered_input.is_null() {
                if let Some(unregister) = self.functions.nv_enc_unregister_resource {
                    let _ = unregister(self.session, self.registered_input);
                }
                self.registered_input = std::ptr::null_mut();
            }
            self.gpu = None;
            self.input_texture = None;
            if !self.bitstream_buffer.is_null() {
                let _ = (self.functions.nv_enc_destroy_bitstream_buffer.unwrap())(
                    self.session,
                    self.bitstream_buffer,
                );
                self.bitstream_buffer = std::ptr::null_mut();
            }
            if !self.input_buffer.is_null() {
                let _ = (self.functions.nv_enc_destroy_input_buffer.unwrap())(
                    self.session,
                    self.input_buffer,
                );
                self.input_buffer = std::ptr::null_mut();
            }
            if !self.session.is_null() {
                // `nvEncDestroyEncoder` also closes the encode session; SDK 12
                // has no separate `nvEncCloseEncodeSession` function pointer.
                let _ = (self.functions.nv_enc_destroy_encoder.unwrap())(self.session);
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

/// GPU colour conversion is on by default. `SMON_GPU_CONVERT=0` forces the old
/// CPU path so both can be compared on the same machine without a rebuild.
fn gpu_convert_enabled() -> bool {
    match std::env::var("SMON_GPU_CONVERT") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// True when `nvEncodeAPI64.dll` can be loaded and the driver answers.
pub fn available() -> bool {
    load().is_ok()
}
