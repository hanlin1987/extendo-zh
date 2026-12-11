//! Screen capture + input injection, one implementation per OS.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::Result;

use crate::protocol::{MouseEvent, Touch};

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
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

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
}

/// Pointer state for viewers that draw the cursor themselves, so moving the
/// mouse needs no video encoding.
#[derive(Clone, Debug)]
pub struct CursorUpdate {
    /// Hotspot position as a fraction of the frame (0.0..=1.0).
    pub x: f32,
    pub y: f32,
    pub visible: bool,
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
