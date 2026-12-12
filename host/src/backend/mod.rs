//! Screen capture + input injection, one implementation per OS.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::protocol::{MouseEvent, Touch};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

/// The pointer arrow the host bakes into frames for viewers that have no
/// cursor of their own. `X` is the black outline, `O` the white fill and `.`
/// leaves the desktop pixel alone.
///
/// Shared between the two places that can draw it: the CPU path
/// (`dxgi::draw_cursor`) and the GPU path (the video processor composites the
/// same shape), so both look identical and the fallback is invisible.
pub const POINTER_ARROW: [&str; 16] = [
    "X...........",
    "XX..........",
    "XOX.........",
    "XOOX........",
    "XOOOX.......",
    "XOOOOX......",
    "XOOOOOX.....",
    "XOOOOOOX....",
    "XOOOOOOOX...",
    "XOOOOOOOOX..",
    "XOOOOOXXXXX.",
    "XOOXOOX.....",
    "XOX.XOOX....",
    "XX..XOOX....",
    "X....XOOX...",
    ".....XXX....",
];
pub const POINTER_ARROW_W: u32 = 13;
pub const POINTER_ARROW_H: u32 = 16;

#[cfg(target_os = "linux")]
mod mutter;
#[cfg(target_os = "linux")]
use mutter as platform;

#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
mod parsec;
#[cfg(windows)]
mod vdd;
mod testsrc;
#[cfg(windows)]
use dxgi as platform;

#[cfg(not(any(target_os = "linux", windows)))]
compile_error!("Extendo supports Linux (GNOME) and Windows hosts only");

/// A captured frame, tightly packed BGRA (stride = width * 4).
///
/// `bgra` is normally the whole picture. When the capture backend can hand the
/// picture over as a GPU texture, `gpu` carries it instead and `bgra` may be
/// empty: the encoder then converts and encodes it without the pixels ever
/// reaching system memory.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// Present when this frame is also available as a GPU texture.
    pub gpu: Option<GpuFrame>,
}

/// The D3D11 device a capture runs on, shared with the encoder.
///
/// One device for both sides is what makes a texture handover possible at all:
/// a texture can only be read by the device that created it (or through a
/// shared handle, which needs a keyed mutex and is slower than the two copies
/// it saves). The capture backend therefore builds the device and the encoder
/// borrows it.
#[cfg(windows)]
pub struct GpuDevice {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

/// The device is created without `D3D11_CREATE_DEVICE_SINGLETHREADED`, which is
/// precisely the flag that turns on the runtime's internal locking, so the
/// capture thread and the encode thread may both call into it. `Send` comes
/// from `windows-rs`; sharing an `Arc` only adds the `Sync` requirement.
#[cfg(windows)]
unsafe impl Sync for GpuDevice {}

/// One cursor bitmap, in the layout a frame uses (BGRA, straight alpha).
///
/// The desktop's pointer is whatever the focused window asked for: an I-beam in
/// a text field, a hand over a link, a resize arrow on a window edge, and in
/// some apps a bitmap of their own. Baking a fixed arrow into the picture made
/// every one of those look identical, so capture now keeps the real shape.
///
/// `serial` is the version of the bitmap: capture bumps it whenever the cursor
/// changes, and the GPU side uploads a new texture only when it sees a
/// different number. An animated cursor therefore costs one small upload per
/// animation frame instead of one per video frame.
#[cfg(windows)]
pub struct CursorSprite {
    pub width: u32,
    pub height: u32,
    /// The pixel the pointer is anchored at, counted from the sprite's corner.
    pub hot_x: u32,
    pub hot_y: u32,
    /// `width * height` pixels, BGRA, straight (non-premultiplied) alpha.
    pub bgra: Arc<Vec<u8>>,
    pub serial: u64,
}

#[cfg(windows)]
impl CursorSprite {
    /// The built-in arrow: drawn until the desktop says what its cursor looks
    /// like, and kept as the last resort if it never says.
    pub fn arrow() -> Self {
        let mut bgra = vec![0u8; (POINTER_ARROW_W * POINTER_ARROW_H * 4) as usize];
        for (y, line) in POINTER_ARROW.iter().enumerate() {
            for (x, c) in line.bytes().enumerate() {
                let i = ((y as u32 * POINTER_ARROW_W + x as u32) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&match c {
                    b'X' => [0, 0, 0, 255],
                    b'O' => [255, 255, 255, 255],
                    _ => [0, 0, 0, 0],
                });
            }
        }
        Self {
            width: POINTER_ARROW_W,
            height: POINTER_ARROW_H,
            hot_x: 0,
            hot_y: 0,
            bgra: Arc::new(bgra),
            // Reserved for the fallback: every real shape gets 1 or more, so a
            // sprite that arrives later always replaces this one.
            serial: 0,
        }
    }
}

/// Where the pointer goes and what it looks like.
///
/// `x`/`y` are the hotspot in frame pixels — the same point the desktop uses —
/// so the sprite's own `hot_x`/`hot_y` has to be subtracted to get its corner.
#[cfg(windows)]
#[derive(Clone)]
pub struct PointerDraw {
    pub x: i32,
    pub y: i32,
    pub sprite: Arc<CursorSprite>,
}

/// A captured picture that still lives in GPU memory.
#[cfg(windows)]
#[derive(Clone)]
pub struct GpuFrame {
    /// BGRA texture owned by the capture ring; valid until the ring wraps.
    pub texture: ID3D11Texture2D,
    /// The device `texture` belongs to — the encoder must be using the same one.
    pub device: Arc<GpuDevice>,
    /// Raised by the encoder when it cannot take a texture (no NVENC, a failed
    /// GPU conversion, a stream that has to be scaled). Capture then also reads
    /// the pixels back, so the CPU paths keep working instead of the session
    /// going black.
    pub need_pixels: Arc<AtomicBool>,
    /// Where to composite the pointer, in frame pixels, and its shape.
    pub cursor: Option<PointerDraw>,
    pub width: u32,
    pub height: u32,
}

/// Off Windows there is no texture to hand over; the type still exists so the
/// `Frame` shape and its literals stay identical on every platform.
#[cfg(not(windows))]
#[derive(Clone)]
pub struct GpuFrame;

#[cfg(not(windows))]
pub struct GpuDevice;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    /// Add a new virtual monitor (Linux: GNOME virtual monitor; Windows: one
    /// from a virtual display driver, else a non-primary monitor).
    Extend,
    /// Show an existing monitor.
    Mirror,
}

pub struct CaptureRequest {
    pub mode: Mode,
    /// Linux: connector name (e.g. "eDP-1"). Windows: monitor index from `--list`.
    pub monitor: Option<String>,
    /// Preferred size; only honoured where the backend can create monitors.
    #[cfg_attr(windows, allow(dead_code))]
    pub width: u32,
    #[cfg_attr(windows, allow(dead_code))]
    pub height: u32,
    /// Draw the pointer into the frames (see [`CursorUpdate`]). Backends that
    /// can't do this ignore it.
    #[cfg_attr(windows, allow(dead_code))]
    pub cursor_overlay: bool,
    /// Send the pointer as [`CursorUpdate`] messages and leave it out of the
    /// frames entirely, so the viewer can draw it at its own refresh rate.
    /// This is what keeps the arrow following the mouse instead of the video
    /// frame rate (v0.4.4).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub cursor_channel: bool,
    /// Windows: switch the virtual display on only while streaming.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub manage_virtual_display: bool,
    /// Frames per second for the synthetic test capture.
    pub fps: u32,
    /// Use the animated test pattern instead of the real screen.
    pub test_pattern: bool,
    /// The session's "keep capturing" switch, owned by the server.
    ///
    /// Whoever takes this screen over - and the app on quit - clears it, and
    /// the capture thread lets go of the monitor as soon as it can. Without it
    /// a replacement viewer waits for the old thread to finish whatever it was
    /// doing, and `DuplicateOutput` allows one duplication per monitor: while
    /// the old one is inside encoder setup that is tens of seconds of
    /// "the screen is held by another app" (v0.8.8).
    pub stop: Option<Arc<AtomicBool>>,
}

/// Pointer state for viewers that draw the cursor themselves, so moving the
/// mouse needs no video encoding.
#[derive(Clone, Debug)]
pub struct CursorUpdate {
    /// Hotspot position as a fraction of the frame.
    ///
    /// Outside `0.0..=1.0` when the pointer is on a neighbouring screen: the
    /// desktop has one pointer, and "which way it left" is only expressible in
    /// coordinates that keep counting past the edge (v0.8.0).
    pub x: f32,
    pub y: f32,
    /// Windows is showing a pointer somewhere on the desktop - not "on this
    /// screen". [`Self::away`] answers that half.
    pub visible: bool,
    /// Which side of this screen the pointer is on, [`away::HERE`] when it is
    /// on it. A viewer that only knows its own picture can then pin the arrow
    /// to that edge instead of hiding it, so the pointer visibly leaves
    /// instead of vanishing (v0.8.0).
    pub away: u8,
    /// Windows is moving or resizing a window, so the frame already carries a
    /// cursor of its own. The viewer uses this to decide whether to draw its
    /// own arrow: two arrows only look wrong when they separate, which is
    /// exactly when this is set (v0.3.32).
    pub dragging: bool,
    /// Frame width the image is sized for, so the viewer can scale it.
    pub source_width: u32,
    /// Which standard Windows cursor this is (see [`CursorShape`]), when the
    /// host recognised it. The viewer draws that shape as vectors, so the
    /// pointer stays sharp at any size and costs one byte instead of a bitmap
    /// (v0.3.34).
    pub shape: Option<CursorShape>,
    /// New cursor image, only when the shape changed and could not be
    /// recognised - a themed or animated cursor still travels as pixels.
    pub image: Option<CursorImage>,
}

/// Where the desktop's single pointer is, relative to the streamed screen.
///
/// Numbered for the wire: zero means "on this screen", so a viewer that does
/// not know the field at all behaves exactly as before.
pub mod away {
    pub const HERE: u8 = 0;
    pub const LEFT: u8 = 1;
    pub const RIGHT: u8 = 2;
    pub const ABOVE: u8 = 3;
    pub const BELOW: u8 = 4;
}

/// The Windows standard cursor shapes, numbered so the wire format stays one
/// byte. Values are fixed: the viewer has the same table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum CursorShape {
    Arrow = 1,
    IBeam = 2,
    Wait = 3,
    Cross = 4,
    UpArrow = 5,
    SizeNwse = 6,
    SizeNesw = 7,
    SizeWe = 8,
    SizeNs = 9,
    SizeAll = 10,
    No = 11,
    Hand = 12,
    AppStarting = 13,
    Help = 14,
    Pin = 15,
    Person = 16,
}

impl CursorShape {
    pub fn from_id(id: u8) -> Option<Self> {
        Some(match id {
            1 => Self::Arrow,
            2 => Self::IBeam,
            3 => Self::Wait,
            4 => Self::Cross,
            5 => Self::UpArrow,
            6 => Self::SizeNwse,
            7 => Self::SizeNesw,
            8 => Self::SizeWe,
            9 => Self::SizeNs,
            10 => Self::SizeAll,
            11 => Self::No,
            12 => Self::Hand,
            13 => Self::AppStarting,
            14 => Self::Help,
            15 => Self::Pin,
            16 => Self::Person,
            _ => return None,
        })
    }

    pub fn id(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Debug)]
pub struct CursorImage {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// Premultiplied RGBA, tightly packed.
    pub rgba: Vec<u8>,
}

pub trait InputSink: Send {
    fn touch(&mut self, touch: Touch);
    fn mouse(&mut self, event: MouseEvent);
    /// X11 keysym (text uses 0x0100_0000 + Unicode code point).
    fn key(&mut self, keysym: u32, pressed: bool);
    /// Session teardown (v0.8.7): let go of everything still held down.
    ///
    /// A viewer that dies - crashed, force-quit, WiFi gone - never sends the
    /// keyup for a key it was holding, and an injected keydown stays in the
    /// host's keyboard state forever: Shift held means everything types in
    /// capitals, Ctrl held means every click becomes a shortcut, and the user
    /// has to reboot to get their keyboard back. Same for a mouse button
    /// (drag stuck) and a touch contact (the screen thinks a finger is still
    /// down). Called once per sink, after the last input can arrive; further
    /// events must be ignored rather than injected.
    fn release_all(&mut self);
}

/// Bookkeeping for [`InputSink::release_all`]: note keys down, forget them on
/// keyup, so the host knows exactly what to let go of when a viewer vanishes.
///
/// An auto-repeating keydown arrives again and again while it is held; a
/// second entry would need a second keyup to cancel, which the viewer never
/// sends - so a repeated press is only recorded once.
pub fn note_key(held: &mut Vec<u32>, keysym: u32, pressed: bool) {
    if pressed {
        if !held.contains(&keysym) {
            held.push(keysym);
        }
    } else {
        held.retain(|k| *k != keysym);
    }
}

/// Same idea for mouse buttons, in a bitmask.
pub fn note_button(mask: &mut u8, bit: u8, pressed: bool) {
    if pressed {
        *mask |= bit;
    } else {
        *mask &= !bit;
    }
}

/// A running capture session. Dropping it stops capture.
pub struct Capture {
    pub frames: Arc<FrameSlot>,
    pub input: Arc<Mutex<Box<dyn InputSink>>>,
    /// Set when the backend honoured `cursor_overlay`.
    pub cursor: Option<std::sync::mpsc::Receiver<CursorUpdate>>,
    /// Viewer can ask the host to stop / resume baking the pointer into the
    /// frames (touch mode). Shared with the capture thread: true = hide.
    pub cursor_hidden: Arc<std::sync::atomic::AtomicBool>,
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

pub fn start(req: &CaptureRequest) -> Result<Capture> {
    if req.test_pattern {
        return testsrc::start(req);
    }
    platform::start(req)
}

pub fn list_monitors() -> Result<Vec<String>> {
    platform::list_monitors()
}

/// One monitor in the order [`CaptureRequest::monitor`] refers to it, sized so
/// the viewer can list "主屏 4096x2160 / 副屏 1440x2560" before connecting.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScreenDesc {
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

pub fn screens() -> Result<Vec<ScreenDesc>> {
    platform::screens()
}

/// Windows only, dev: `--rotate-test`. Plugs in a Parsec virtual display,
/// turns it both ways and reports what actually happened.
pub fn rotate_test() -> Result<Vec<String>> {
    #[cfg(windows)]
    {
        platform::rotate_test()
    }
    #[cfg(not(windows))]
    {
        anyhow::bail!("--rotate-test is Windows only")
    }
}

/// Windows only: make sure dragging a window moves its contents live.
///
/// With "show window contents while dragging" off, Windows draws a bare
/// outline until the mouse is released, so a remote viewer sees the dragged
/// window jump only at the end. The flag lives in the per-user display
/// preferences and is routinely switched off by "performance" tweaks, so it
/// is worth checking once at startup. Does nothing on Linux.
pub fn ensure_live_window_drag() {
    #[cfg(windows)]
    {
        dxgi::ensure_drag_full_windows();
    }
}

/// Windows only: what the pointer placement depends on (desktop rect,
/// Windows panel orientation, DXGI rotation). `None` elsewhere.
pub fn diagnose() -> Option<Result<Vec<String>>> {
    #[cfg(windows)]
    {
        Some(dxgi::diag())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows only, dev: how many desktop duplicators one output will hand out at
/// the same time. Decides whether two sessions can share a screen.
pub fn dup_test() -> Option<Result<Vec<String>>> {
    #[cfg(windows)]
    {
        Some(dxgi::dup_test())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows only: whether a virtual display driver for "extend" is
/// installed. `None` where extend works without it (Linux/GNOME).
pub fn virtual_display_installed() -> Option<bool> {
    #[cfg(windows)]
    {
        Some(parsec::installed() || vdd::installed())
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows only: true when extend uses Virtual Display Driver, whose screen
/// can also stay on between connections. Parsec's exists only while
/// Extendo runs.
pub fn virtual_display_can_stay_on() -> bool {
    #[cfg(windows)]
    {
        !parsec::installed() && vdd::installed()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Windows only: the tablet size the virtual display lacked on the last
/// connection, so the tablet letterboxed.
pub fn virtual_display_missing_size() -> Option<(u32, u32)> {
    #[cfg(windows)]
    {
        parsec::missing_size()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Windows only: turns the managed virtual display off while no tablet is
/// connected, so windows don't land on a screen nobody can see.
pub fn virtual_display_idle() {
    #[cfg(windows)]
    if vdd::installed() && vdd::display_count() > 0 {
        match vdd::set_display_count(0) {
            Ok(()) => log::info!("virtual display off until a tablet connects"),
            Err(e) => log::debug!("virtual display: {e:#}"),
        }
    }
}

/// Windows only: installs Parsec Virtual Display Driver and adds the
/// tablet's `size` to its sizes (asks for admin).
pub fn install_virtual_display(size: Option<(u32, u32)>) {
    #[cfg(windows)]
    parsec::install(size);
    #[cfg(not(windows))]
    let _ = size;
}

/// Single-slot mailbox: the producer overwrites, the consumer always gets the
/// newest frame. Old frames are dropped instead of queuing up latency.
#[derive(Default)]
pub struct FrameSlot {
    state: Mutex<SlotState>,
    ready: Condvar,
}

#[derive(Default)]
struct SlotState {
    frame: Option<Frame>,
    error: Option<String>,
}

impl FrameSlot {
    pub fn put(&self, frame: Frame) {
        self.state.lock().unwrap().frame = Some(frame);
        self.ready.notify_one();
    }

    pub fn fail(&self, error: String) {
        self.state.lock().unwrap().error = Some(error);
        self.ready.notify_one();
    }

    /// Waits up to `timeout` for a new frame. `Err` means capture died.
    pub fn take(&self, timeout: Duration) -> Result<Option<Frame>, String> {
        let guard = self.state.lock().unwrap();
        let (mut guard, _) = self
            .ready
            .wait_timeout_while(guard, timeout, |s| s.frame.is_none() && s.error.is_none())
            .unwrap();
        if let Some(e) = guard.error.take() {
            return Err(e);
        }
        Ok(guard.frame.take())
    }
}

#[cfg(test)]
mod release_tests {
    use super::{note_button, note_key};

    /// 按住不放时系统会连着发 keydown；每一条都记账的话，一次 keyup 只能
    /// 删掉一条，会话结束时会把用户早就松开的键再补一次 up。
    #[test]
    fn a_held_key_is_recorded_once() {
        let mut held = Vec::new();
        for _ in 0..5 {
            note_key(&mut held, 0xffe1, true); // 按住 Shift
        }
        assert_eq!(held, vec![0xffe1]);
        note_key(&mut held, 0xffe1, false);
        assert!(held.is_empty(), "松开之后不应该还留着: {held:?}");
    }

    /// 会话收尾是倒序松开的：后按的先放开，免得 Ctrl 还按着就把下一个键
    /// 送成了组合键。
    #[test]
    fn release_lets_go_the_last_key_first() {
        let mut held = Vec::new();
        note_key(&mut held, 0xffe3, true); // Control
        note_key(&mut held, 0x63, true); // c
        let order: Vec<u32> = held.into_iter().rev().collect();
        assert_eq!(order, vec![0x63, 0xffe3]);
    }

    /// 同一个键按下两次再松开一次，账本要清空（autorepeat 不能把账本越记越长）。
    #[test]
    fn a_released_key_never_comes_back() {
        let mut held = Vec::new();
        note_key(&mut held, 0x61, true);
        note_key(&mut held, 0x61, true);
        note_key(&mut held, 0x61, false);
        assert!(held.is_empty());
    }

    /// 鼠标键是位图：左键按住两次只算一次，松开左键不影响右键。
    #[test]
    fn mouse_buttons_are_a_set_of_bits() {
        let mut mask = 0u8;
        note_button(&mut mask, 1, true);
        note_button(&mut mask, 1, true);
        note_button(&mut mask, 2, true);
        assert_eq!(mask, 0b11);
        note_button(&mut mask, 1, false);
        assert_eq!(mask, 0b10, "松开左键不该把右键也清掉");
    }
}
