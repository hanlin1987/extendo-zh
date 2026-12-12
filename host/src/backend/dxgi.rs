//! Windows backend: DXGI Desktop Duplication for capture, SendInput for touch.
//!
//! Windows has no public API to create a monitor, so extend mode adds one
//! through a virtual display driver (Parsec VDD, see parsec.rs, or Virtual
//! Display Driver, see vdd.rs) and otherwise streams an existing non-primary
//! monitor.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use rayon::prelude::*;
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, MapVirtualKeyW, MAPVK_VK_TO_VSC,
};
use windows::Win32::UI::Input::Pointer::{
    InjectTouchInput, InitializeTouchInjection, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT,
    POINTER_FLAG_INRANGE, POINTER_FLAG_PRIMARY, POINTER_FLAG_UPDATE, POINTER_FLAG_UP,
    POINTER_FLAGS, POINTER_INFO, POINTER_TOUCH_INFO, TOUCH_FEEDBACK_NONE,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetForegroundWindow, GetGUIThreadInfo, GetIconInfo, GetSystemMetrics,
    GetWindowThreadProcessId, LoadCursorW, CURSORINFO, CURSOR_SHOWING, CURSOR_SUPPRESSED,
    GUITHREADINFO, GUI_INMOVESIZE, HCURSOR, ICONINFO, PT_TOUCH, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::System::SystemInformation::GetTickCount;

use super::{parsec, vdd};
use super::{
    away, note_button, note_key, Capture, CaptureRequest, CursorImage, CursorShape, CursorSprite,
    CursorUpdate, Frame, FrameSlot, GpuDevice, GpuFrame, InputSink, Mode, PointerDraw, ScreenDesc,
};
use crate::protocol::{MouseButton, MouseEvent, Touch, TouchAction};

struct OutputInfo {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput1,
    name: String,
    rect: RECT,
}

impl OutputInfo {
    fn is_primary(&self) -> bool {
        self.rect.left == 0 && self.rect.top == 0
    }
    fn width(&self) -> u32 {
        (self.rect.right - self.rect.left) as u32
    }
    fn height(&self) -> u32 {
        (self.rect.bottom - self.rect.top) as u32
    }
}

fn enumerate_outputs() -> Result<Vec<OutputInfo>> {
    let mut out = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for a in 0.. {
            let adapter = match factory.EnumAdapters1(a) {
                Ok(adapter) => adapter,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(e.into()),
            };
            for o in 0.. {
                let output = match adapter.EnumOutputs(o) {
                    Ok(output) => output,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e.into()),
                };
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                let len = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
                out.push(OutputInfo {
                    adapter: adapter.clone(),
                    output: output.cast()?,
                    name: String::from_utf16_lossy(&desc.DeviceName[..len]),
                    rect: desc.DesktopCoordinates,
                });
            }
        }
    }
    Ok(out)
}

pub fn list_monitors() -> Result<Vec<String>> {    Ok(enumerate_outputs()?
        .iter()
        .enumerate()
        .map(|(i, o)| {
            format!(
                "{i}: {} {}x{} at ({}, {}){}",
                o.name,
                o.width(),
                o.height(),
                o.rect.left,
                o.rect.top,
                if o.is_primary() { " primary" } else { "" }
            )
        })
        .collect())
}

/// Monitors in enumeration order, which is the order `CaptureRequest::monitor`
/// indexes into (`--list` prints the same sequence).
pub fn screens() -> Result<Vec<ScreenDesc>> {
    Ok(enumerate_outputs()?
        .iter()
        .map(|o| ScreenDesc {
            width: o.width(),
            height: o.height(),
            primary: o.is_primary(),
        })
        .collect())
}

/// Dev diagnostic (`--dup-test`): how many duplicators will one output hand
/// out at the same time?
///
/// The retry loop in `start` below assumes "one per output, held by whichever
/// app got there first". That belief came from an older Windows, and Sunshine
/// and Extendo do share a screen in practice, so measure it instead. Each
/// attempt builds its own D3D11 device, which is exactly what a second session
/// would do.
pub fn dup_test() -> Result<Vec<String>> {
    let outputs = enumerate_outputs()?;
    let target = outputs.first().ok_or_else(|| anyhow!("no monitors found"))?;
    let mut lines = vec![format!(
        "output 0: {} {}x{}",
        target.name,
        target.width(),
        target.height()
    )];
    let mut held: Vec<IDXGIOutputDuplication> = Vec::new();
    for i in 1..=3u32 {
        let attempt = unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &target.adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice")?;
            let dev = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
            target.output.DuplicateOutput(&dev)
        };
        match attempt {
            Ok(dup) => {
                lines.push(format!("duplicator #{i} on its own device: OK"));
                held.push(dup);
            }
            Err(e) => lines.push(format!(
                "duplicator #{i} on its own device: FAILED 0x{:08X} {}",
                e.code().0 as u32,
                e.message()
            )),
        }
    }
    lines.push(format!("{} duplicator(s) still held", held.len()));
    if held.is_empty() {
        lines.push(
            "hint: 0x8000FFFF on every attempt almost always means this runs in an RDP \
             session - desktop duplication is unavailable over Remote Desktop. Run it \
             while logged in at the machine itself."
                .to_string(),
        );
    }
    Ok(lines)
}

/// Everything the pointer handling depends on, one line per monitor: the
/// desktop rect, the orientation Windows reports for the panel, and the
/// rotation DXGI hands to duplication. The last one is what decides whether
/// frames arrive already turned and whether the pointer coordinates still
/// describe the unturned desktop.
/// Dev helper: plug in a Parsec virtual display, rotate it both ways and
/// report what the driver actually did. `--rotate-test`.
pub fn rotate_test() -> Result<Vec<String>> {
    let mut lines = Vec::new();
    let mut line = |s: String| {
        println!("{s}");
        lines.push(s);
    };
    if !parsec::installed() {
        anyhow::bail!("Parsec Virtual Display Driver is not installed");
    }
    line(format!(
        "adding a virtual display for a portrait 1080x1726 tablet..."
    ));
    let display = parsec::add(1080, 1726, |name| find_output(name).is_some())?;
    let name = display.name().to_string();
    match find_output(&name) {
        Some(t) => line(format!(
            "fresh display {name}: desktop {}x{}",
            t.width(),
            t.height()
        )),
        None => line(format!("fresh display {name}: not found on the desktop")),
    }
    // Tablet landscape: the portrait monitor has to turn.
    if let Some(t) = find_output(&name) {
        let ok = orient_to_tablet(&t, 1726, 1080);
        let now = find_output(&name);
        line(format!(
            "orient to landscape (tablet 1726x1080): called={ok}, now {}x{}",
            now.as_ref().map(|t| t.width()).unwrap_or(0),
            now.as_ref().map(|t| t.height()).unwrap_or(0),
        ));
    }
    // And back to portrait.
    if let Some(t) = find_output(&name) {
        let ok = orient_to_tablet(&t, 1080, 1726);
        let now = find_output(&name);
        line(format!(
            "orient to portrait (tablet 1080x1726): called={ok}, now {}x{}",
            now.as_ref().map(|t| t.width()).unwrap_or(0),
            now.as_ref().map(|t| t.height()).unwrap_or(0),
        ));
    }
    drop(display);
    line("virtual display removed".into());
    Ok(lines)
}

/// Turns "show window contents while dragging" back on when it is off.
///
/// With it off, Windows paints only a dashed outline while a window is being
/// dragged and repaints once on release: a remote viewer therefore sees the
/// window jump at the end and nothing in between, which looks exactly like a
/// broken screen stream. The preference is per user and performance "tweaks"
/// commonly switch it off, so check and fix it once at startup.
pub fn ensure_drag_full_windows() {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETDRAGFULLWINDOWS,
        SPI_SETDRAGFULLWINDOWS, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    unsafe {
        // A Win32 BOOL is a plain 4-byte int; taking an i32 here avoids the
        // BOOL type (which lives in a different module across windows crate
        // releases).
        let mut on: i32 = 0;
        let got = SystemParametersInfoW(
            SPI_GETDRAGFULLWINDOWS,
            0,
            Some(&mut on as *mut i32 as *mut std::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if got.is_err() || on != 0 {
            return;
        }
        match SystemParametersInfoW(
            SPI_SETDRAGFULLWINDOWS,
            1,
            None,
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        ) {
            Ok(()) => log::info!(
                "turned on \u{201c}show window contents while dragging\u{201d}: a dragged window now moves live on the remote screen instead of jumping on release"
            ),
            Err(e) => log::warn!("could not turn on live window dragging: {e}"),
        }
    }
}

pub fn diag() -> Result<Vec<String>> {    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};

    let mut lines = Vec::new();
    for (i, o) in enumerate_outputs()?.iter().enumerate() {
        let mut line = format!(
            "{i}: {} desktop {}x{} at ({}, {}){}",
            o.name,
            o.width(),
            o.height(),
            o.rect.left,
            o.rect.top,
            if o.is_primary() { " primary" } else { "" }
        );

        // Windows' own idea of how the panel is turned (0/90/180/270).
        let mut name: Vec<u16> = o.name.encode_utf16().collect();
        name.push(0);
        let mut dm = DEVMODEW::default();
        dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        let ok = unsafe {
            EnumDisplaySettingsW(
                windows::core::PCWSTR(name.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut dm,
            )
        };
        if ok.as_bool() {
            // Printer and display fields share one union in DEVMODEW.
            let orientation = unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation.0 };
            line.push_str(&format!(
                " | windows-mode {}x{} orientation {} (0/1/2/3 = 0/90/180/270)",
                dm.dmPelsWidth, dm.dmPelsHeight, orientation
            ));
        } else {
            line.push_str(" | windows-mode unknown");
        }

        // What duplication reports; this is what the capture path uses.
        match Duplicator::new(
            o,
            false,
            None,
            Arc::new(AtomicBool::new(false)),
            None,
            false,
            Arc::new(AtomicBool::new(false)),
            false,
        ) {
            Ok(d) => {
                let desc = unsafe { d.dup.GetDesc() };
                line.push_str(&format!(
                    " | dxgi-rotation {} (1=none 2=90 3=180 4=270) dxgi-mode {}x{}",
                    desc.Rotation.0, desc.ModeDesc.Width, desc.ModeDesc.Height
                ));
            }
            Err(e) => line.push_str(&format!(
                " | dxgi-rotation unavailable while Extendo is capturing ({e:#})"
            )),
        }
        lines.push(line);
    }
    Ok(lines)
}

fn find_output(device: &str) -> Option<OutputInfo> {
    enumerate_outputs()
        .ok()?
        .into_iter()
        .find(|o| o.name == device)
}

/// Windows' own rotation for a monitor: 0/1/2/3 for 0°/90°/180°/270°.
fn windows_orientation(device: &str) -> Option<u32> {
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let name: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
    };
    ok.as_bool()
        .then(|| unsafe { dm.Anonymous1.Anonymous2.dmDisplayOrientation.0 })
}

/// Turns the monitor picked for the tablet upright (or back) so the desktop
/// matches the tablet's current shape: stand the tablet up and the monitor
/// goes portrait, lay it down and it goes landscape. The picture then fills
/// the screen without bars, with no manual display settings. Only ever
/// touches the monitor chosen for the tablet, never the primary one.
/// Returns true when the desktop layout changed.
fn orient_to_tablet(target: &OutputInfo, tablet_w: u32, tablet_h: u32) -> bool {
    use windows::Win32::Graphics::Gdi::{
        ChangeDisplaySettingsExW, CDS_UPDATEREGISTRY, DISP_CHANGE_SUCCESSFUL,
        DM_DISPLAYORIENTATION, DM_PELSWIDTH, DM_PELSHEIGHT, DMDO_270, DMDO_90, DMDO_DEFAULT,
        ENUM_CURRENT_SETTINGS, DEVMODEW, EnumDisplaySettingsW,
    };
    if tablet_w == 0 || tablet_h == 0 {
        log::info!("orientation: tablet size unknown, leaving {} as it is", target.name);
        return false;
    }
    if target.is_primary() {
        log::info!("orientation: {} is the primary screen, never turning it", target.name);
        return false;
    }
    const SLACK: f32 = 1.05; // within 5% the shape already matches
    let want_portrait = tablet_h as f32 > tablet_w as f32 * SLACK;
    let is_portrait = target.height() as f32 > target.width() as f32 * SLACK;
    if want_portrait == is_portrait {
        log::info!(
            "orientation: tablet {}x{}, {} is {}x{} — already matches",
            tablet_w,
            tablet_h,
            target.name,
            target.width(),
            target.height()
        );
        return false;
    }
    let name: Vec<u16> = target
        .name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let device = windows::core::PCWSTR(name.as_ptr());
    let matches = |o: &Option<OutputInfo>| {
        o.as_ref()
            .is_some_and(|t| (t.height() > t.width()) == want_portrait)
    };
    // What the driver has right now: both the pixel size and the orientation
    // number decide how the desktop is turned, and drivers disagree about
    // which pair of them means "landscape". Read them, then try every
    // sensible combination and keep the first one that really turns the
    // desktop.
    let mut cur = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let mut cur_w = target.width();
    let mut cur_h = target.height();
    let mut cur_rot = 0u32;
    unsafe {
        if EnumDisplaySettingsW(device, ENUM_CURRENT_SETTINGS, &mut cur).as_bool() {
            cur_w = cur.dmPelsWidth;
            cur_h = cur.dmPelsHeight;
            cur_rot = cur.Anonymous1.Anonymous2.dmDisplayOrientation.0;
        }
    }
    // Turning 90° swaps the pixel size; the other order is what the panel
    // reports when it is already turned. Try the swapped size first, it is
    // the one a rotation actually needs.
    let mut sizes: Vec<(u32, u32)> = Vec::new();
    if cur_w != cur_h {
        sizes.push((cur_h, cur_w));
        sizes.push((cur_w, cur_h));
    } else {
        sizes.push((cur_w, cur_h));
    }
    // Portrait is always a real rotation away from the panel's landscape
    // mode. Landscape may be the plain default *or* a rotation back from an
    // earlier portrait pass, so try both orders.
    let rotations = if want_portrait {
        [DMDO_90, DMDO_270, DMDO_DEFAULT]
    } else {
        [DMDO_DEFAULT, DMDO_90, DMDO_270]
    };
    let mut tried: Vec<String> = Vec::new();
    for rot in rotations {
        for &(w, h) in &sizes {
            if rot.0 == cur_rot && w == cur_w && h == cur_h {
                continue; // exactly what the driver already has
            }
            let mut dm = DEVMODEW::default();
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            dm.dmFields = DM_DISPLAYORIENTATION | DM_PELSWIDTH | DM_PELSHEIGHT;
            // Printer and display fields share one union in DEVMODEW.
            dm.Anonymous1.Anonymous2.dmDisplayOrientation = rot;
            dm.dmPelsWidth = w;
            dm.dmPelsHeight = h;
            unsafe {
                let rc = ChangeDisplaySettingsExW(device, Some(&dm), None, CDS_UPDATEREGISTRY, None);
                if rc != DISP_CHANGE_SUCCESSFUL {
                    tried.push(format!("{w}x{h}@{}=refused {}", rot.0, rc.0));
                    continue;
                }
            }
            // Let Windows re-layout the desktop before checking.
            std::thread::sleep(Duration::from_millis(500));
            // Some virtual display drivers accept a mode and silently keep
            // the old layout: check the desktop really moved.
            if matches(&find_output(&target.name)) {
                log::info!(
                    "orientation: turned {} to {} ({}x{}, rotation {}) for the {}x{} tablet",
                    target.name,
                    if want_portrait { "portrait" } else { "landscape" },
                    w,
                    h,
                    rot.0,
                    tablet_w,
                    tablet_h
                );
                return true;
            }
            tried.push(format!("{w}x{h}@{} ignored", rot.0));
        }
    }
    log::warn!(
        "orientation: could not turn {} to {} ({}); the tablet will letterbox",
        target.name,
        if want_portrait { "portrait" } else { "landscape" },
        tried.join(", "),
    );
    false
}

fn pick_output(req: &CaptureRequest) -> Result<OutputInfo> {
    let mut outputs = enumerate_outputs()?;
    if outputs.is_empty() {
        bail!("no monitors found");
    }
    if let Some(m) = &req.monitor {
        let index: usize = m
            .parse()
            .context("--monitor must be an index from --list")?;
        if index >= outputs.len() {
            bail!("monitor {index} does not exist; see --list");
        }
        return Ok(outputs.swap_remove(index));
    }
    let index = match req.mode {
        Mode::Extend => match outputs.iter().rposition(|o| !o.is_primary()) {
            Some(i) => i,
            None => {
                log::warn!(
                    "only one monitor, so mirroring it. To extend, click \"Set up extend\" \
                     in Extendo (installs Parsec Virtual Display Driver)"
                );
                0
            }
        },
        Mode::Mirror => outputs.iter().position(|o| o.is_primary()).unwrap_or(0),
    };
    Ok(outputs.swap_remove(index))
}

pub fn start(req: &CaptureRequest) -> Result<Capture> {
    // Extend: give the tablet its own virtual monitor for this connection
    // only. Parsec Virtual Display Driver if installed, else Virtual Display
    // Driver.
    let mut virtual_on = false;
    let mut parsec_display: Option<parsec::Display> = None;
    let mut chosen: Option<OutputInfo> = None;
    let extend = req.mode == Mode::Extend && req.monitor.is_none();
    if extend && parsec::installed() {
        log::info!(
            "adding a virtual display for the tablet ({}x{})",
            req.width,
            req.height
        );
        match parsec::add(req.width, req.height, |name| find_output(name).is_some()) {
            Ok(display) => {
                chosen = find_output(display.name());
                parsec_display = Some(display);
            }
            Err(e) => log::warn!("{e:#}"),
        }
    }
    if chosen.is_none() && extend && req.manage_virtual_display && vdd::installed() {
        if vdd::output_name().is_none() {
            log::info!(
                "adding a virtual display for the tablet ({}x{})",
                req.width,
                req.height
            );
            if let Err(e) = vdd::turn_on(req.width, req.height, || vdd::output_name().is_some()) {
                log::warn!("{e:#}");
            }
        }
        if let Some(device) = vdd::output_name() {
            vdd::set_resolution(&device, req.width, req.height);
            chosen = find_output(&device);
            virtual_on = true;
        }
    }
    let mut target = match chosen {
        Some(t) => t,
        None => pick_output(req)?,
    };
    // Match the monitor's shape to the tablet's (portrait or landscape) so
    // the picture always fills the screen. Extend only: mirroring the primary
    // screen must stay as the user set it.
    if req.mode == Mode::Extend {
        orient_to_tablet(&target, req.width, req.height);
        // The desktop rect moved with the orientation; look it up again.
        if let Some(t) = find_output(&target.name) {
            target = t;
        }
    }
    let name = target.name.clone();
    log::info!("capturing {name} ({}x{})", target.width(), target.height());

    // The pointer as its own channel (v0.4.4). The viewer draws the arrow
    // itself, so moving the mouse costs no capture, no encode and no
    // bandwidth, and the arrow moves at the mouse's rate instead of the
    // stream's.
    let (cursor_tx, cursor_rx) = if req.cursor_channel {
        let (tx, rx) = mpsc::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let slot = Arc::new(FrameSlot::default());
    let rect = Arc::new(Mutex::new(target.rect));
    // 会话自己的「还在采集吗」开关（v0.8.8）。接管方按掉它，采集线程立刻
    // 放开屏幕，新会话不用等旧线程收尾——旧线程可能正卡在编码器建立里。
    let running = req
        .stop
        .clone()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(true)));
    // Viewer-driven "stop baking the pointer" switch (touch mode). Default is
    // false: the arrow is drawn into the frames, exactly as before.
    let cursor_hidden = Arc::new(AtomicBool::new(false));
    // Texture handover: the captured picture goes to the encoder as a D3D11
    // texture instead of an 8 MB readback plus upload per frame. Only useful
    // when NVENC does the encoding — a software or MFT encoder needs pixels.
    // `SMON_GPU_CAPTURE=0` turns it off, for A/B testing and as a way out if a
    // driver misbehaves.
    let gpu_frames = crate::nvenc::available()
        && std::env::var("SMON_GPU_CAPTURE").map_or(true, |v| {
            let v = v.trim().to_ascii_lowercase();
            v != "0" && v != "off" && v != "false"
        });
    if !gpu_frames {
        log::info!("capture keeps frames in system memory (GPU texture handover off)");
    }
    // Raised when the encoder cannot use a texture, so the CPU paths still get
    // their pixels.
    let need_pixels = Arc::new(AtomicBool::new(!gpu_frames));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
    {
        let slot = slot.clone();
        let rect = rect.clone();
        let running = running.clone();
        let monitor = req.monitor.clone();
        let mode = req.mode;
        let device = name.clone();
        let cursor_overlay = req.cursor_overlay;
        let cursor_hidden = cursor_hidden.clone();
        let need_pixels = need_pixels.clone();
        thread::Builder::new().name("dxgi".into()).spawn(move || {
            // Desktop duplication blocks in the driver waiting for the next
            // present; at NORMAL priority that wait ends later than the
            // desktop actually changed, and every frame is late by that much.
            crate::server::raise_thread_priority("capture");
            // COM objects are not Send: re-enumerate inside the capture thread.
            let result = (|| -> Result<()> {
                let req = CaptureRequest {
                    mode,
                    monitor,
                    width: 0,
                    height: 0,
                    cursor_overlay: false,
                    cursor_channel: false,
                    manage_virtual_display: false,
                    fps: 0,
                    test_pattern: false,
                    // The real switch is `running`, cloned from the session's
                    // request; this lookup-only request must not own one.
                    stop: None,
                };
                // Same monitor as chosen above, looked up again by name.
                let target = match find_output(&device) {
                    Some(t) => t,
                    None => pick_output(&req)?,
                };
                // DuplicateOutput only allows one duplication per output. It
                // can be held for minutes by another mirroring app, so keep
                // retrying while the session is alive instead of failing the
                // whole connection after a few seconds: the moment the other
                // app lets go of the screen, streaming starts on its own.
                let mut attempts: u32 = 0;
                let mut dup = loop {
                    if !running.load(Ordering::Relaxed) {
                        return Err(anyhow!(
                            "screen capture cancelled while the display was still held by another app"
                        ));
                    }
                    match Duplicator::new(
                        &target,
                        cursor_overlay,
                        cursor_tx.clone(),
                        cursor_hidden.clone(),
                        None,
                        gpu_frames,
                        need_pixels.clone(),
                        false,
                    ) {
                        Ok(d) => break d,
                        Err(e) => {
                            attempts += 1;
                            if attempts % 10 == 1 {
                                log::warn!(
                                    "screen capture is held by another app ({attempts} attempts so far); keep retrying until it is released: {e}"
                                );
                            }
                            std::thread::sleep(dup_retry_pause(attempts));
                        }
                    }
                };
                let _ = ready_tx.send(Ok(()));
                dup.run(&slot, &rect, &running)
            })();
            if let Err(e) = result {
                let msg = format!("{e:#}");
                let _ = ready_tx.send(Err(anyhow!(msg.clone())));
                slot.fail(msg);
            }
        })?;
    }
    ready_rx
        .recv()
        .map_err(|_| anyhow!("capture thread exited"))?
        .with_context(|| format!("cannot capture {name}"))?;

    let stop_flag = running.clone();
    Ok(Capture {
        frames: slot,
        input: Arc::new(Mutex::new(Box::new(MouseInput {
            rect,
            pressed: false,
            carry: (0.0, 0.0),
            scroll_carry: (0.0, 0.0),
            touch_ready: false,
            touch_broken_until: None,
            touch_fails: 0,
            touch_map: Vec::new(),
            touch_pos: Vec::new(),
            keys_down: Vec::new(),
            buttons_down: 0,
            closed: false,
        }))),
        // Set only when the viewer asked for the pointer as its own channel;
        // otherwise the arrow is drawn into the frames (or not shown at all).
        cursor: cursor_rx,
        cursor_hidden,
        stop: Some(Box::new(move || {
            stop_flag.store(false, Ordering::Relaxed);
            if let Some(display) = parsec_display {
                // Unplug it once capture has let go of it.
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(500));
                    drop(display);
                });
            }
            if virtual_on {
                // Remove the virtual monitor once capture has let go of it.
                thread::spawn(|| {
                    thread::sleep(Duration::from_millis(500));
                    match vdd::set_display_count(0) {
                        Ok(()) => log::info!("virtual display removed"),
                        Err(e) => log::warn!("couldn't remove the virtual display: {e:#}"),
                    }
                });
            }
        })),
    })
}

struct Duplicator {
    /// `\\.\DISPLAYn`, to find the monitor again after a layout change.
    name: String,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// The same device, shareable with the encoder. A texture can only be read
    /// by the device that created it, so this is what lets a captured frame be
    /// encoded without a round trip through system memory.
    gpu_device: Arc<GpuDevice>,
    /// Whether frames are delivered as GPU textures (`gpu_convert` path).
    gpu_frames: bool,
    /// Set by the encoder when it cannot take a texture; frames then also carry
    /// pixels so the CPU paths keep working.
    need_pixels: Arc<AtomicBool>,
    /// BGRA textures the captured picture is copied into, rotated per frame.
    /// Three deep because the encoder may still be reading the frame before
    /// last while the next one is being written.
    ring: Vec<(ID3D11Texture2D, u32, u32)>,
    ring_idx: usize,
    output: IDXGIOutput1,
    dup: IDXGIOutputDuplication,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    /// Pointer hotspot in desktop coordinates, plus whether it is shown.
    cursor: (i32, i32, bool),
    /// Whether the client wants the pointer arrow drawn into the frames.
    /// A phone has no cursor of its own, so it asks for this; a pure viewing
    /// desktop client has no usable pointer either and asks for the same, so
    /// exactly one arrow (the real one) ends up on screen.
    cursor_overlay: bool,
    /// Top-left corner of this monitor in desktop coordinates, subtracted
    /// from the pointer position before drawing it into the frame.
    origin: (i32, i32),
    /// This monitor's size in desktop coordinates: together with `origin` it
    /// says whether the pointer is on *this* screen at all.
    size: (i32, i32),
    /// Display rotation (`DXGI_MODE_ROTATION`): the desktop content in the
    /// captured frames is turned by this much, so anything drawn into the
    /// frame (the pointer arrow) has to be turned the same way.
    rotation: u32,
    /// The encoder's device was refused for this monitor, so this capture runs
    /// on a device of its own and frames carry pixels instead of textures.
    device_rejected: bool,
    /// Whether this duplication has handed out a frame at all yet. The first
    /// one is taken even when the desktop has not changed: without it a static
    /// desktop leaves the viewer at a spinner until something happens to move
    /// (v0.8.8).
    delivered: bool,
    /// Whether the last frame handed out carried pixels. When it did not and
    /// the encoder now wants them, the same picture is read back and handed
    /// over again instead of waiting for the desktop to change.
    last_had_pixels: bool,
    /// When that re-hand is allowed again - a few hundred milliseconds apart,
    /// not once per idle slice.
    last_pixel_resend: Option<Instant>,
    /// Set when the viewer draws the pointer itself: the position goes out as
    /// a [`CursorUpdate`] instead of being drawn into the picture.
    cursor_tx: Option<mpsc::Sender<CursorUpdate>>,
    /// Viewer-driven "hide the baked pointer" switch: the phone's touch mode
    /// tells the host to stop drawing the arrow into the frames.
    cursor_hidden: Arc<AtomicBool>,
    /// Last pointer state handed to `cursor_tx`, so an unchanged pointer
    /// sends nothing. Coordinates are desktop ones plus where the pointer is
    /// relative to this monitor ([`place`]), because a move within the same
    /// spot on another screen is not a change the viewer can see.
    sent_cursor: Option<(i32, i32, u8, bool, usize)>,
    /// When the pointer last moved or changed state. While it is moving the
    /// capture loop waits in short slices, so the position flows at the
    /// mouse's own rate even when the picture behind it is parked - which is
    /// every moment the pointer is busy on *another* monitor (v0.8.0).
    last_pointer_move: Instant,
    /// When the last pointer-triggered frame was captured, for the rate limit.
    last_pointer_frame: Instant,
    /// When the last update went out on the cursor channel, for the heartbeat.
    last_cursor_send: Instant,
    /// When `GetCursorInfo` first stopped reporting a cursor. The pointer is
    /// only treated as hidden once [`CURSOR_HIDE_GRACE`] has passed.
    hidden_since: Option<Instant>,
    /// The last `(where the pointer is, flags)` pair written to the log, so
    /// the capture loop reports a change once instead of every iteration.
    last_pointer_log: Option<(u8, u32)>,
    /// Whether the last sample thought Windows was moving or resizing a
    /// window, i.e. the frame already carries a cursor of its own.
    last_drag: bool,
    /// The `HCURSOR` handle the shape in [`Self::shape`] was read from.
    /// Windows keeps one handle per cursor shape, so a change here is exactly
    /// "the pointer became a different arrow" (v0.3.33).
    shape_key: Option<usize>,
    /// Bitmap of the current shape, sent to the viewer once per change.
    shape: Option<CursorImage>,
    /// Shape key already handed to the viewer, so a heartbeat does not repeat
    /// the pixels and a new session still gets them once.
    sent_shape: Option<usize>,
    /// The desktop's real cursor, as handed over by DXGI. Desktop duplication
    /// excludes the pointer from the picture and reports the shape separately
    /// (`GetFramePointerShape`); keeping it means the baked pointer is the one
    /// the physical screen shows - I-beam, hand, resize arrow, a themed set.
    /// `None` until the first frame that carries one.
    pointer: Option<Arc<CursorSprite>>,
    /// Buffer reused by `GetFramePointerShape`: a shape arrives when it changes
    /// (and on the first frame after duplication starts), not per frame.
    pointer_buf: Vec<u8>,
    /// Version of [`Self::pointer`], bumped on every new shape so the GPU side
    /// knows when to re-upload its cursor texture.
    pointer_serial: u64,
    /// Shape read through GDI, used while DXGI has not handed one over yet.
    gdi_sprite: Option<(usize, Arc<CursorSprite>)>,
}

/// The fastest a pointer-only change may force a full capture + encode when
/// the arrow is baked into the frames. Every such frame costs an 8 MB readback
/// and a whole encode for a 16x16 dot, while the encoder can only consume
/// about one frame per its own interval - so letting the mouse's event rate
/// drive capture is what starves real frames (v0.4.4).
const POINTER_FRAME_MIN: Duration = Duration::from_millis(20);

/// How long `AcquireNextFrame` waits when nothing suggests work is coming.
const CAPTURE_WAIT_MS: u32 = 100;

/// How long it waits while the pointer is moving and the viewer draws the
/// arrow itself. 125 slices a second is the mouse's own reporting rate; a
/// longer slice would step the arrow, and only the *wait* is repeated - a
/// frame that arrives returns from `AcquireNextFrame` immediately.
const POINTER_SLICE_MS: u32 = 8;

/// How long after the last pointer move the short slices stop.
///
/// Long enough to bridge the gap between two strokes of a drag (a mouse can
/// pause for 200 ms mid-gesture), short enough that a parked mouse goes back
/// to the idle wait almost at once.
const POINTER_FAST_WINDOW: Duration = Duration::from_millis(300);

/// How long `GetCursorInfo` may report "no cursor" before the viewer is told
/// the pointer is gone.
///
/// Windows blanks `CURSOR_SHOWING` for a moment in perfectly ordinary use: at
/// the end of a drag (the system switches over to the drag image), while a
/// menu is tracking the mouse, and when a window snaps to an edge. Believing
/// the very first such sample turned the arrow off, and with the picture then
/// parked nothing sampled the pointer again, so it never came back until the
/// user happened to move the mouse (v0.3.25).
const CURSOR_HIDE_GRACE: Duration = Duration::from_millis(200);

/// How often an unchanged pointer state is repeated on the cursor channel.
///
/// The phone draws the arrow itself, so it can lose it without the host
/// noticing: a decoder reconfigure, an activity redraw or a resize all drop
/// the view. Repeating the state costs ten bytes a second and puts the arrow
/// back on its own.
const CURSOR_HEARTBEAT: Duration = Duration::from_millis(1000);

/// How long to wait before asking for the monitor again.
///
/// `DuplicateOutput` allows one duplication per monitor, so a viewer that
/// takes over from another one has to wait for the old capture to let go -
/// which it now does within a slice. A quarter of a second for the first
/// couple of seconds keeps that hand-over off the user's clock; after that the
/// holder is some other app (a game streamer, a remote desktop) and there is
/// no hurry.
fn dup_retry_pause(attempts: u32) -> Duration {
    if attempts <= 8 {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(1500)
    }
}

impl Duplicator {
    fn new(
        target: &OutputInfo,
        cursor_overlay: bool,
        cursor_tx: Option<mpsc::Sender<CursorUpdate>>,
        cursor_hidden: Arc<AtomicBool>,
        gpu: Option<Arc<GpuDevice>>,
        gpu_frames: bool,
        need_pixels: Arc<AtomicBool>,
        // This capture already found out that the encoder's device cannot
        // duplicate this monitor; don't ask it again (see below).
        device_rejected: bool,
    ) -> Result<Self> {
        unsafe {
            let create_device = || -> Result<(ID3D11Device, ID3D11DeviceContext)> {
                let mut device = None;
                let mut context = None;
                D3D11CreateDevice(
                    &target.adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice")?;
                Ok((
                    device.ok_or_else(|| anyhow!("no D3D11 device"))?,
                    context.ok_or_else(|| anyhow!("no D3D11 context"))?,
                ))
            };
            let (mut gpu_device, reused) = match gpu {
                Some(g) if !device_rejected => (g, true),
                _ => {
                    let (device, context) = create_device()?;
                    (Arc::new(GpuDevice { device, context }), false)
                }
            };
            let mut rejected = device_rejected;
            let mut duplicated = target.output.DuplicateOutput(&gpu_device.device);
            // A reused device was made for the monitor this session started on.
            // If the layout moved the screen to another adapter, duplication is
            // refused; a private device still works, and `need_pixels` keeps the
            // stream correct at the cost of the texture handover.
            //
            // The refusal is permanent for the session: asking again on every
            // rebuild (a lock screen or a UAC prompt rebuilds duplication every
            // couple of seconds) logged the same warning forever and built a
            // second device each time (v0.8.8).
            if duplicated.is_err() && reused {
                let why = match &duplicated {
                    Err(e) => format!("{e}"),
                    Ok(_) => String::new(),
                };
                log::warn!(
                    "duplicating {} with the encoder's device failed ({why}); capture keeps a device of its own for the rest of the session",
                    target.name
                );
                rejected = true;
                let (device, context) = create_device()?;
                gpu_device = Arc::new(GpuDevice { device, context });
                duplicated = target.output.DuplicateOutput(&gpu_device.device);
            }
            let dup = duplicated
                .context("DuplicateOutput (another app may already be duplicating this screen)")?;
            let device = gpu_device.device.clone();
            let context = gpu_device.context.clone();
            let dupl_desc = dup.GetDesc();
            // EXTENDO_ROTATION overrides the detected turn while testing on a
            // monitor whose driver reports the wrong one (1 = none, 2/3/4 = 90°/180°/270°).
            let detected = dupl_desc.Rotation.0 as u32;
            // Some virtual display drivers turn the desktop but keep telling
            // DXGI "no rotation"; then the frames arrive on their side and the
            // tablet shows a portrait picture inside a landscape screen.
            // Windows' own orientation field still has the truth.
            let mut rotation = detected;
            if rotation == 1 {
                let mode_landscape = dupl_desc.ModeDesc.Width > dupl_desc.ModeDesc.Height;
                let desk_landscape = target.width() > target.height();
                if mode_landscape != desk_landscape {
                    if let Some(o) = windows_orientation(&target.name) {
                        if o != 0 {
                            rotation = o + 1;
                            log::info!(
                                "orientation: {} is turned {}° but DXGI reported none; turning the frames instead",
                                target.name,
                                o * 90
                            );
                        }
                    }
                }
            }
            let rotation = std::env::var("EXTENDO_ROTATION")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|r| (1..=4).contains(r))
                .unwrap_or(rotation);
            log::info!(
                "capturing at rotation {} (reported {}, mode {}x{}, desktop {}x{})",
                rotation,
                detected,
                dupl_desc.ModeDesc.Width,
                dupl_desc.ModeDesc.Height,
                target.width(),
                target.height()
            );
            // Turning the picture is done on the CPU (`rotate_frame`), which
            // needs the pixels: only an unturned monitor keeps them in VRAM.
            let mut gpu_frames = gpu_frames;
            if gpu_frames && rotation != 1 {
                log::info!(
                    "GPU texture handover off: {} is turned {}°, and the turn is done on the CPU",
                    target.name,
                    (rotation - 1) * 90
                );
                gpu_frames = false;
            }
            if gpu_frames && rejected {
                // The encoder is on another device than this capture, so a
                // texture cannot be handed over at all: the frames travel
                // through system memory instead. Said once, here - not once
                // per rebuild.
                log::info!(
                    "GPU texture handover off: {} refused the encoder's device, so the picture goes through system memory",
                    target.name
                );
                gpu_frames = false;
            }
            if !gpu_frames {
                // No texture to hand over means the encoder must get pixels,
                // or every frame arrives empty and the stream stays black.
                need_pixels.store(true, Ordering::Relaxed);
            }
            Ok(Self {
                name: target.name.clone(),
                device,
                context,
                gpu_device,
                gpu_frames,
                need_pixels,
                device_rejected: rejected,
                ring: Vec::new(),
                ring_idx: 0,
                output: target.output.clone(),
                dup,
                staging: None,
                cursor: (0, 0, false),
                cursor_overlay,
                cursor_tx,
                cursor_hidden,
                sent_cursor: None,
                last_pointer_frame: Instant::now(),
                last_cursor_send: Instant::now(),
                last_pointer_move: Instant::now(),
                hidden_since: None,
                last_pointer_log: None,
                last_drag: false,
                shape_key: None,
                shape: None,
                sent_shape: None,
                pointer: None,
                pointer_buf: Vec::new(),
                pointer_serial: 0,
                gdi_sprite: None,
                origin: (target.rect.left, target.rect.top),
                size: (target.width() as i32, target.height() as i32),
                rotation,
                delivered: false,
                last_had_pixels: false,
                last_pixel_resend: None,
            })
        }
    }

    /// Captures until `running` clears. A mode change, UAC prompt, lock
    /// screen or display layout change breaks duplication (or moves the
    /// screen to another output); then it starts over on the same monitor
    /// instead of ending the session. Only a monitor that stays gone ends it.
    fn run(&mut self, slot: &FrameSlot, rect: &Mutex<RECT>, running: &AtomicBool) -> Result<()> {
        let mut last_loss: Option<Instant> = None;
        let mut backoff = Duration::from_millis(200);
        loop {
            let Err(e) = self.capture(slot, running) else {
                return Ok(());
            };
            if !running.load(Ordering::Relaxed) {
                return Ok(());
            }
            // The lock screen or a UAC prompt keeps taking access away until
            // it closes: wait longer each time while losses come quickly.
            if last_loss.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(2));
            } else {
                backoff = Duration::from_millis(200);
                log::info!("desktop duplication lost ({e:#}), recreating");
            }
            last_loss = Some(Instant::now());
            self.reopen(running)?;
            let desc = unsafe { self.output.GetDesc()? };
            *rect.lock().unwrap() = desc.DesktopCoordinates;
            self.origin = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
            self.size = (
                desc.DesktopCoordinates.right - desc.DesktopCoordinates.left,
                desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top,
            );
        }
    }

    /// A fresh duplication of the same monitor, looked up again by name.
    /// Waits while the monitor is there but can't be duplicated (lock screen,
    /// UAC prompt); fails once it has been off the desktop for 5 s.
    fn reopen(&mut self, running: &AtomicBool) -> Result<()> {
        let mut gone_since: Option<Instant> = None;
        loop {
            thread::sleep(Duration::from_millis(200));
            if !running.load(Ordering::Relaxed) {
                return Ok(());
            }
            let Some(target) = find_output(&self.name) else {
                let since = *gone_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(5) {
                    bail!("{} is no longer on the desktop", self.name);
                }
                continue;
            };
            gone_since = None;
            if let Ok(fresh) = Duplicator::new(
                &target,
                self.cursor_overlay,
                self.cursor_tx.clone(),
                self.cursor_hidden.clone(),
                // Reuse the device the encoder is built on, so the texture
                // handover survives a lock screen or an unlock.
                Some(self.gpu_device.clone()),
                self.gpu_frames,
                self.need_pixels.clone(),
                self.device_rejected,
            ) {
                *self = fresh;
                return Ok(());
            }
        }
    }

    /// Hands the pointer to a viewer that draws the arrow itself.
    ///
    /// Nothing is sent while the pointer stands still, so a parked mouse costs
    /// nothing. The shape travels with the update, but only when it changes:
    /// an arrow becoming a resize arrow is a handful of bytes once, while the
    /// position keeps flowing at the mouse's own rate.
    fn push_cursor(&mut self, drag: bool, hcursor: HCURSOR) {
        let Some(tx) = self.cursor_tx.clone() else {
            return;
        };
        let (w, h) = self.size;
        if w <= 0 || h <= 0 {
            return;
        }
        // Windows keeps one handle per cursor shape, so the handle is the
        // shape's identity. Reading the pixels only when it changes keeps the
        // per-packet path free of GDI calls (v0.3.33).
        //
        // A standard cursor is recognised by that handle and travels as a
        // one-byte id: the viewer draws the shape as vectors, which stays
        // sharp at whatever size the phone picks. Pixels are only read for
        // cursors that are not part of the system table, such as a themed set
        // (v0.3.34).
        let shape_key = hcursor.0 as usize;
        let vector = cursor_shape_id(hcursor);
        if vector.is_some() {
            if self.shape_key != Some(shape_key) {
                self.shape_key = Some(shape_key);
                log::info!("pointer shape {vector:?} (drawn as vectors)");
            }
            self.shape = None;
            // If the pointer later turns into a themed cursor, that one must
            // be sent even though a bitmap was sent for an earlier shape.
            self.sent_shape = None;
        } else if self.shape_key != Some(shape_key) {
            self.shape_key = Some(shape_key);
            self.shape = cursor_shape(hcursor);
            if let Some(s) = &self.shape {
                log::info!("pointer shape {}x{} hotspot {},{}", s.width, s.height, s.hot_x, s.hot_y);
            }
        }
        // Where the pointer is relative to this monitor is part of the state:
        // the desktop has one pointer, and crossing to the next screen is a
        // change the viewer must see even though nothing here moved. It used
        // to be a bool that meant "on this monitor", which is why leaving was
        // indistinguishable from a hidden pointer and the arrow simply
        // disappeared at the edge (v0.8.0).
        //
        // `drag` rides along as its own flag instead of forcing the pointer
        // "away": whether a second arrow is acceptable is the viewer's call,
        // and pinning it here took the pointer off the packet-rate path
        // during every drag (v0.3.32).
        let spot = place(self.cursor, self.origin, self.size);
        let state = (self.cursor.0, self.cursor.1, spot, drag, shape_key);
        // Repeat an unchanged state now and then: the viewer can lose the
        // arrow on its own (see [`CURSOR_HEARTBEAT`]) and only the host can
        // put it back.
        if self.sent_cursor == Some(state) && self.last_cursor_send.elapsed() < CURSOR_HEARTBEAT {
            return;
        }
        // One line, once per connection: enough to tell "the host thinks the
        // pointer is elsewhere" apart from "the phone lost the arrow" without
        // a rebuild (v0.3.26).
        if self.sent_cursor.is_none() {
            log::info!(
                "pointer channel: cursor ({}, {}), monitor origin ({}, {}), size {}x{}, {}",
                self.cursor.0,
                self.cursor.1,
                self.origin.0,
                self.origin.1,
                w,
                h,
                describe(spot)
            );
        }
        // The pixels go out when the shape changes and on the first update of
        // a session; afterwards the viewer keeps the one it has.
        let image = if vector.is_some() {
            None
        } else if self.sent_shape != Some(shape_key) {
            self.sent_shape = Some(shape_key);
            self.shape.clone()
        } else {
            None
        };
        // v0.8.6: cross-screen pointer removed. Coordinates stay inside 0..1
        // and a pointer off this monitor is simply hidden - the viewer no
        // longer gets a direction to pin an arrow to an edge.
        let update = CursorUpdate {
            x: ((self.cursor.0 - self.origin.0) as f32 / w as f32).clamp(0.0, 1.0),
            y: ((self.cursor.1 - self.origin.1) as f32 / h as f32).clamp(0.0, 1.0),
            visible: spot != POINTER_HIDDEN,
            away: away::HERE,
            dragging: drag,
            source_width: w as u32,
            shape: vector,
            image,
        };
        if tx.send(update).is_err() {
            // The viewer is gone; stop paying for the channel.
            self.cursor_tx = None;
            return;
        }
        self.sent_cursor = Some(state);
        self.last_cursor_send = Instant::now();
    }

    fn capture(&mut self, slot: &FrameSlot, running: &AtomicBool) -> Result<()> {
        let mut checked = Instant::now();
        let mut size_logged = false;
        while running.load(Ordering::Relaxed) {
            // Sample the pointer *before* waiting for a frame, not after it.
            // With the picture parked, `AcquireNextFrame` only ever times
            // out; sampling after it meant the pointer was never looked at
            // again, so one wrong "hidden" became permanent. That is exactly
            // what happened when a drag between monitors ended: Windows
            // blanked `CURSOR_SHOWING` for a single moment, the phone was
            // told the pointer was gone, and it stayed gone until the mouse
            // moved (v0.3.25).
            //
            // Windows has one pointer for the whole desktop, so where it is
            // has to be asked for in desktop coordinates. `PointerPosition`
            // from the duplication info is documented as "the desktop image"
            // of *this* output, but drivers disagree: on a secondary monitor
            // it can arrive in global desktop coordinates, which is how the
            // arrow ended up drawn outside the picture (invisible). Ask the
            // system instead: `GetCursorInfo` is desktop coordinates and
            // telling us whether Windows is showing the arrow at all.
            let before = self.cursor;
            let (found, flags, hcursor) = match desktop_pointer() {
                Some(((x, y), flags, h)) => (Some((x, y)), flags, h),
                None => (None, 0, HCURSOR::default()),
            };
            self.cursor = match found {
                Some((x, y)) => {
                    self.hidden_since = None;
                    (x, y, true)
                }
                None => {
                    // Keep the last known spot: the viewer only needs to know
                    // that the pointer is gone, not where it would have been.
                    // A momentary blank is ignored entirely.
                    let since = *self.hidden_since.get_or_insert_with(Instant::now);
                    (
                        self.cursor.0,
                        self.cursor.1,
                        since.elapsed() >= CURSOR_HIDE_GRACE,
                    )
                }
            };
            let here = pointer_on(self.cursor, self.origin, self.size);
            let spot = place(self.cursor, self.origin, self.size);
            // Windows composites the real cursor into the desktop image while
            // it moves or resizes a window. The frame therefore carries an
            // arrow of its own, and ours must step aside for the duration -
            // two arrows is what a fast drag looked like (v0.3.31).
            let drag = dragging_window();
            if drag != self.last_drag {
                log::info!(
                    "pointer overlay {} while a window is being dragged",
                    if drag { "handed to the frame" } else { "back on the cursor channel" }
                );
                self.last_drag = drag;
            }
            // One line whenever the answer changes, with the raw flags that
            // produced it. "The host thinks the pointer is on the other
            // monitor" and "the host has no pointer at all" look identical
            // from the tablet, and only this line tells them apart (v0.3.27).
            if self.last_pointer_log != Some((spot, flags)) {
                log::info!(
                    "pointer: ({}, {}) flags 0x{:x} -> {} (monitor {}x{} at {}, {})",
                    self.cursor.0,
                    self.cursor.1,
                    flags,
                    describe(spot),
                    self.size.0,
                    self.size.1,
                    self.origin.0,
                    self.origin.1
                );
                self.last_pointer_log = Some((spot, flags));
            }
            let here_before = pointer_on(before, self.origin, self.size);
            let pointer_moved = self.cursor != before;
            let channel = self.cursor_tx.is_some();
            if pointer_moved {
                self.last_pointer_move = Instant::now();
            }

            // Pointer as its own channel: send the position, draw nothing.
            if channel {
                self.push_cursor(drag, hcursor);
            }

            // The encoder wants pixels (it has to scale, or encode on the CPU)
            // but the last frame went out as a texture only, and its decision
            // came after that frame was taken. Waiting for the desktop to
            // change is what a viewer spends at a spinner: on a parked screen
            // the next picture can be tens of seconds away. Read the picture
            // we still hold back out and hand it over again (v0.8.8).
            if self.gpu_frames
                && self.need_pixels.load(Ordering::Relaxed)
                && !self.last_had_pixels
                && self
                    .last_pixel_resend
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
            {
                self.last_pixel_resend = Some(Instant::now());
                if let Some(mut frame) = self.resend_last_frame()? {
                    self.composite_pointer(&mut frame, hcursor, channel);
                    self.last_had_pixels = !frame.bgra.is_empty();
                    slot.put(frame);
                }
            }

            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // The wait doubles as the pointer's sampling period. With the
            // picture parked, `AcquireNextFrame` only ever times out, so a
            // long wait meant the position was read ten times a second - fine
            // while the pointer is on this screen (a move there wakes the
            // duplication immediately) and visibly steppy while it is on
            // another one, where nothing here changes at all. Short slices
            // while the mouse is moving cost four cheap syscalls per slice and
            // go back to the idle wait 300 ms after it stops (v0.8.0).
            let wait_ms = if channel && self.last_pointer_move.elapsed() < POINTER_FAST_WINDOW {
                POINTER_SLICE_MS
            } else {
                CAPTURE_WAIT_MS
            };
            let acquired = unsafe { self.dup.AcquireNextFrame(wait_ms, &mut info, &mut resource) };
            match acquired {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    // Switching Windows to "Duplicate" takes the monitor off
                    // the desktop without any error; frames just stop.
                    if checked.elapsed() >= Duration::from_secs(1) {
                        checked = Instant::now();
                        if find_output(&self.name).is_none() {
                            bail!("{} is no longer on the desktop", self.name);
                        }
                    }
                    continue;
                }
                Err(e) => return Err(e.into()),
            }

            // The cursor's shape arrives with the frame, not inside the desktop
            // image: duplication reports it when it changes (and once when the
            // session starts), so this costs a few kilobytes a session rather
            // than anything per frame.
            if info.PointerShapeBufferSize > 0 {
                if let Err(e) = self.read_pointer_shape(info.PointerShapeBufferSize) {
                    // Keep whatever shape we already have: one bad read must
                    // not cost the pointer for the rest of the session.
                    log::warn!("pointer shape: {e:#}");
                }
            }

            // A pointer that only moved is not a new picture, so it must not
            // cost a capture. Three cases:
            //   * the viewer draws the arrow itself -> nothing to re-encode;
            //   * the arrow is baked into the frames -> re-encode, but rate
            //     limited: a mouse reports far faster than the encoder runs,
            //     and a full-screen readback per report is exactly what
            //     starves the frames that actually changed;
            //   * the pointer is on another monitor -> only *leaving* this one
            //     needs a frame, to wipe the arrow it left behind.
            //
            // `here_before` is what covers the wipe: it stays true for the
            // frame where the pointer disappears or crosses to the other
            // screen, and pulls one last picture through.
            let pointer_only = info.LastPresentTime == 0 && pointer_moved;
            let pointer_frame_due = pointer_only
                && (here || here_before)
                && self.cursor_overlay
                && !channel
                // A hidden pointer (the viewer's touch mode) changes nothing
                // visible, so it must not pull frames through at 50 Hz.
                && !self.cursor_hidden.load(Ordering::Relaxed)
                && self.last_pointer_frame.elapsed() >= POINTER_FRAME_MIN;
            if pointer_frame_due {
                self.last_pointer_frame = Instant::now();
            }

            // The first frame is taken whatever the frame info says. A
            // duplication that just started still has the desktop in it, but
            // reports "nothing new" while the screen sits still - and the
            // viewer cannot be shown anything before the stream has a frame at
            // all, so it would spin until someone happened to move the mouse
            // (v0.8.8).
            let first = !self.delivered;
            let desktop_changed = info.LastPresentTime != 0;
            let frame = if desktop_changed || pointer_frame_due || first {
                resource
                    .as_ref()
                    .map(|r| self.copy_frame(r, desktop_changed || first))
                    .transpose()
            } else {
                Ok(None)
            };
            unsafe {
                let _ = self.dup.ReleaseFrame();
            }
            if let Some(mut frame) = frame? {
                if !size_logged {
                    size_logged = true;
                    log::info!(
                        "duplication surface {}x{}, rotation {}",
                        frame.width,
                        frame.height,
                        self.rotation
                    );
                }
                self.delivered = true;
                // Duplication hands out the surface in the panel's native
                // orientation; turn it by `Rotation` so everything after this
                // (sizing, pointer placement) works in desktop space.
                frame = rotate_frame(frame, self.rotation);
                self.composite_pointer(&mut frame, hcursor, channel);
                self.last_had_pixels = !frame.bgra.is_empty();
                slot.put(frame);
            }
        }
        Ok(())
    }

    /// Draws this screen's pointer into `frame`, for viewers that have no
    /// pointer of their own.
    ///
    /// The desktop has exactly one pointer, so only the monitor it is actually
    /// on may draw it. Without this check a secondary screen kept a stale arrow
    /// in its corner while the pointer was busy on another display.
    fn composite_pointer(&mut self, frame: &mut Frame, hcursor: HCURSOR, channel: bool) {
        if channel || !self.cursor_overlay {
            return;
        }
        if !pointer_on(self.cursor, self.origin, self.size) {
            return;
        }
        // A hidden pointer (the viewer's touch mode) changes nothing visible,
        // so it is never drawn: the pointer still lands under the finger, it
        // just isn't baked into the picture.
        if self.cursor_hidden.load(Ordering::Relaxed) {
            return;
        }
        // `self.cursor` is desktop coordinates, the frame is this monitor's
        // picture: subtract the monitor origin, the same way the rotation is
        // already undone above so both live in desktop space.
        let (ox, oy) = (self.origin.0, self.origin.1);
        let (cx, cy) = (self.cursor.0 - ox, self.cursor.1 - oy);
        // A texture frame has no pixels to write into: the pointer rides along
        // as a second video-processor stream instead, composited by the encoder
        // on the GPU. When the pixels happen to be there anyway (CPU fallback),
        // draw them in so the two paths cannot disagree.
        let sprite = self.pointer_sprite(hcursor);
        if let Some(gpu) = frame.gpu.as_mut() {
            gpu.cursor = Some(PointerDraw {
                x: cx,
                y: cy,
                sprite: sprite.clone(),
            });
        }
        if frame.gpu.is_none() || !frame.bgra.is_empty() {
            draw_cursor(frame, &sprite, cx, cy);
        }
    }

    /// The picture this capture last handed over, again - this time with its
    /// pixels. See the `need_pixels` re-hand in [`Self::capture`].
    fn resend_last_frame(&mut self) -> Result<Option<Frame>> {
        if !self.gpu_frames || self.ring.is_empty() {
            return Ok(None);
        }
        let i = (self.ring_idx + self.ring.len() - 1) % self.ring.len();
        let (texture, w, h) = self.ring[i].clone();
        let bgra = self.read_back(&texture, w, h)?;
        Ok(Some(Frame {
            width: w,
            height: h,
            bgra,
            gpu: Some(GpuFrame {
                texture,
                device: self.gpu_device.clone(),
                need_pixels: self.need_pixels.clone(),
                cursor: None,
                width: w,
                height: h,
            }),
        }))
    }

    fn copy_frame(&mut self, resource: &IDXGIResource, desktop_changed: bool) -> Result<Frame> {
        unsafe {
            let texture: ID3D11Texture2D = resource.cast()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let (w, h) = (desc.Width, desc.Height);

            // VRAM path: copy the desktop surface into one of our own textures
            // and hand that to the encoder, so the picture never travels back to
            // the CPU. The copy is a GPU-to-GPU blit (~0.1 ms at 1080p) and it
            // also means the surface can be released immediately.
            if self.gpu_frames && desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
                let stale =
                    !matches!(self.ring.first(), Some((_, rw, rh)) if *rw == w && *rh == h);
                if stale {
                    self.ring.clear();
                    self.ring_idx = 0;
                    for _ in 0..3 {
                        let tex = crate::gpu_convert::create_texture(
                            &self.device,
                            w,
                            h,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                        )?;
                        self.ring.push((tex, w, h));
                    }
                }
                // A pointer-only frame repeats the desktop that is already in
                // the ring: the pointer is composited by the encoder, not
                // written into this texture, so copying 16 MB again at 2560x1600
                // would move the same picture through the GPU for nothing. The
                // previous slot still holds it and is not reused until the next
                // real desktop frame advances the ring past it.
                if !desktop_changed
                    && self.ring_idx > 0
                    && !self.need_pixels.load(Ordering::Relaxed)
                {
                    let previous = self.ring[(self.ring_idx - 1) % self.ring.len()].0.clone();
                    return Ok(Frame {
                        width: w,
                        height: h,
                        bgra: Vec::new(),
                        gpu: Some(GpuFrame {
                            texture: previous,
                            device: self.gpu_device.clone(),
                            need_pixels: self.need_pixels.clone(),
                            cursor: None,
                            width: w,
                            height: h,
                        }),
                    });
                }
                let slot = self.ring_idx % self.ring.len();
                self.ring_idx = self.ring_idx.wrapping_add(1);
                let target = self.ring[slot].0.clone();
                self.context.CopyResource(&target, &texture);
                // Pixels are only read when something downstream needs them
                // (a software/MFT encoder, a stream that has to be scaled).
                let bgra = if self.need_pixels.load(Ordering::Relaxed) {
                    self.read_back(&texture, w, h)?
                } else {
                    Vec::new()
                };
                return Ok(Frame {
                    width: w,
                    height: h,
                    bgra,
                    gpu: Some(GpuFrame {
                        texture: target,
                        device: self.gpu_device.clone(),
                        need_pixels: self.need_pixels.clone(),
                        cursor: None,
                        width: w,
                        height: h,
                    }),
                });
            }
            if self.gpu_frames {
                // Unusual surface format (HDR is R16G16B16A16_FLOAT): the video
                // processor path is set up for 8-bit BGRA, so stay on the CPU.
                self.gpu_frames = false;
                log::info!(
                    "GPU texture handover off: the desktop surface is {:?}, not 8-bit BGRA",
                    desc.Format
                );
            }

            let bgra = self.read_back(&texture, w, h)?;
            Ok(Frame {
                width: w,
                height: h,
                bgra,
                gpu: None,
            })
        }
    }

    /// Copy a BGRA texture into a staging texture and map it into memory. This
    /// is the old path, kept for the cases where something downstream needs the
    /// pixels: a software encoder, a scaled stream, or the CPU arrow draw.
    fn read_back(&mut self, texture: &ID3D11Texture2D, w: u32, h: u32) -> Result<Vec<u8>> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let needs_new = !matches!(&self.staging, Some((_, sw, sh)) if *sw == w && *sh == h);
            if needs_new {
                let mut staging_desc = desc;
                staging_desc.Usage = D3D11_USAGE_STAGING;
                staging_desc.BindFlags = 0;
                staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                staging_desc.MiscFlags = 0;
                staging_desc.MipLevels = 1;
                staging_desc.ArraySize = 1;
                let mut staging = None;
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
                let staging = staging.ok_or_else(|| anyhow!("no staging texture"))?;
                self.staging = Some((staging, w, h));
            }
            let (staging, _, _) = self.staging.as_ref().unwrap();
            let (w, h) = (w as usize, h as usize);
            self.context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h);
            let mut bgra = Vec::with_capacity(w * h * 4);
            for row in 0..h {
                bgra.extend_from_slice(&src[row * pitch..row * pitch + w * 4]);
            }
            self.context.Unmap(staging, 0);
            Ok(bgra)
        }
    }

    /// Reads the desktop's cursor shape out of the duplication.
    ///
    /// `size` is what the frame info says the buffer needs. This only runs when
    /// the shape changed, and it is the one place that knows the three layouts
    /// DXGI uses: a 32-bit bitmap with real alpha, a bitmap whose
    /// "invert the screen" pixels are marked by alpha `0xFF`, and a monochrome
    /// AND/XOR pair (what a text I-beam still is).
    fn read_pointer_shape(&mut self, size: u32) -> Result<()> {
        if size == 0 || size > 1 << 20 {
            bail!("pointer shape buffer size {size} is out of range");
        }
        self.pointer_buf.resize(size as usize, 0);
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let mut required = 0u32;
        let mut shape = unsafe {
            self.dup.GetFramePointerShape(
                size,
                self.pointer_buf.as_mut_ptr() as *mut _,
                &mut required,
                &mut info,
            )
        };
        // The size from the frame info and the size the call wants can disagree
        // when the desktop changed the cursor again in between; one retry with
        // the size it asked for settles it.
        if shape.is_err() && required as usize > self.pointer_buf.len() {
            self.pointer_buf.resize(required as usize, 0);
            shape = unsafe {
                self.dup.GetFramePointerShape(
                    required,
                    self.pointer_buf.as_mut_ptr() as *mut _,
                    &mut required,
                    &mut info,
                )
            };
        }
        shape.map_err(|e| anyhow!("GetFramePointerShape failed: {e}"))?;

        let serial = self.pointer_serial + 1;
        let sprite = pointer_sprite(&self.pointer_buf, &info, serial)
            .ok_or_else(|| anyhow!("unusable pointer shape (type {}, {}x{})", info.Type, info.Width, info.Height))?;
        // Some drivers report the shape buffer on every frame instead of only
        // on a change. An identical bitmap is not a new shape: keeping the old
        // serial is what stops the GPU side from re-uploading it every frame.
        if let Some(prev) = &self.pointer {
            if prev.width == sprite.width
                && prev.height == sprite.height
                && prev.hot_x == sprite.hot_x
                && prev.hot_y == sprite.hot_y
                && prev.bgra.as_slice() == sprite.bgra.as_slice()
            {
                return Ok(());
            }
        }
        if self.pointer.is_none() {
            log::info!(
                "pointer shape {}x{} type {}, hotspot {},{}",
                sprite.width,
                sprite.height,
                info.Type,
                sprite.hot_x,
                sprite.hot_y
            );
        } else {
            log::debug!(
                "pointer shape {}x{} type {}",
                sprite.width,
                sprite.height,
                info.Type
            );
        }
        self.pointer_serial = serial;
        self.pointer = Some(Arc::new(sprite));
        Ok(())
    }

    /// What to bake for `hcursor`.
    ///
    /// DXGI's shape wins: it is the bitmap the screen is showing right now,
    /// themed sets and animation frames included. It only arrives attached to a
    /// frame, though, so for the first frames of a session - and on a desktop
    /// that never sends one - fall back to reading the handle through GDI, and
    /// to the built-in arrow if that fails too.
    fn pointer_sprite(&mut self, hcursor: HCURSOR) -> Arc<CursorSprite> {
        if let Some(sprite) = &self.pointer {
            return sprite.clone();
        }
        let key = hcursor.0 as usize;
        if let Some((k, sprite)) = &self.gdi_sprite {
            if *k == key {
                return sprite.clone();
            }
        }
        self.pointer_serial += 1;
        let sprite = match cursor_shape(hcursor) {
            Some(image) => Arc::new(sprite_from_image(&image, self.pointer_serial)),
            None => Arc::new(CursorSprite::arrow()),
        };
        self.gdi_sprite = Some((key, sprite.clone()));
        sprite
    }
}

/// Where Windows says the pointer is, in desktop coordinates, or `None` when
/// it is hidden (full-screen playback, lock screen, a game that grabs it).
///
/// One call answers both questions and, unlike the duplication frame info,
/// the coordinate space is unambiguous, so the caller can place the arrow on
/// whichever monitor it belongs to.
/// Where the pointer is, together with the raw `CURSORINFO.flags` it came with.
///
/// The flags are returned so the capture loop can put them in a log line: when
/// the arrow goes missing, "which bits did Windows actually set" is the first
/// thing worth knowing, and guessing at it wastes a build.
fn desktop_pointer() -> Option<((i32, i32), u32, HCURSOR)> {
    unsafe {
        let mut info = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut info).is_err() {
            return None;
        }
        let flags = info.flags.0;
        // Only a *cleared* pair means "there is really no pointer here".
        //
        // `CURSOR_SHOWING` (0x1) says Windows is drawing it.
        // `CURSOR_SUPPRESSED` (0x2) says it is hidden because the last input
        // was a touch or a pen - which is the ordinary state right after
        // tapping the tablet. Windows may report that as 0x3 (both bits) or
        // as 0x2 (suppression only, showing cleared), and the second form is
        // why v0.3.26 was not enough: testing `SHOWING` alone still called it
        // "no pointer" (v0.3.27).
        //
        // Suppression exists for the local screen. A remote viewer is being
        // driven by a mouse and needs the arrow to aim with, so it must not
        // inherit it. The states that genuinely should hide the arrow (lock
        // screen, full-screen video, a UAC prompt) clear both bits.
        if flags & (CURSOR_SHOWING.0 | CURSOR_SUPPRESSED.0) == 0 {
            return None;
        }
        Some(((info.ptScreenPos.x, info.ptScreenPos.y), flags, info.hCursor))
    }
}

/// Is Windows moving or resizing a window right now?
///
/// Duplication is documented as not containing the pointer, and it does not -
/// except while a window is being dragged: DWM then composites the real
/// cursor into the desktop it hands out. The frame carries an arrow, and a
/// viewer that also draws one shows two. They only separate when the mouse
/// outruns the video, which is why a *fast* drag was the first time it was
/// visible.
///
/// `GUI_INMOVESIZE` is the system's own answer to "is a move/size loop
/// running", set by the window manager itself, so no heuristics about button
/// state are needed (v0.3.31).
fn dragging_window() -> bool {
    unsafe {
        // Ask about the thread that owns the foreground window: passing 0 is
        // documented as "the foreground thread" by some sources and "the
        // calling thread" by others, and the calling thread is this capture
        // worker, which never drags anything.
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return false;
        }
        let tid = GetWindowThreadProcessId(hwnd, None);
        if tid == 0 {
            return false;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info).is_err() {
            return false;
        }
        (info.flags & GUI_INMOVESIZE).0 != 0
    }
}

/// Standard cursor resources, by MAKEINTRESOURCE id.
const STD_CURSORS: &[(u16, CursorShape)] = &[
    (32512, CursorShape::Arrow),
    (32513, CursorShape::IBeam),
    (32514, CursorShape::Wait),
    (32515, CursorShape::Cross),
    (32516, CursorShape::UpArrow),
    (32642, CursorShape::SizeNwse),
    (32643, CursorShape::SizeNesw),
    (32644, CursorShape::SizeWe),
    (32645, CursorShape::SizeNs),
    (32646, CursorShape::SizeAll),
    (32648, CursorShape::No),
    (32649, CursorShape::Hand),
    (32650, CursorShape::AppStarting),
    (32651, CursorShape::Help),
    (32671, CursorShape::Pin),
    (32672, CursorShape::Person),
];

static STD_HANDLES: std::sync::OnceLock<Vec<(usize, CursorShape)>> = std::sync::OnceLock::new();

/// Which standard cursor a live handle is, if it is one.
///
/// Windows keeps one handle per shape for the whole session, and
/// `LoadCursorW` hands back that same handle, so an id from the system's own
/// table is exact - no bitmap comparison needed. Verified against
/// `GetCursorInfo` on a real desktop: the arrow is `0x10003`, which is what
/// `IDC_ARROW` resolves to (v0.3.34).
///
/// A themed or animated cursor has a handle of its own and returns `None`;
/// those still travel as pixels.
fn cursor_shape_id(hcursor: HCURSOR) -> Option<CursorShape> {
    if hcursor.is_invalid() {
        return None;
    }
    let table = STD_HANDLES.get_or_init(|| unsafe {
        STD_CURSORS
            .iter()
            .filter_map(|(id, shape)| {
                let h = LoadCursorW(None, PCWSTR(*id as usize as *const u16)).ok()?;
                if h.is_invalid() {
                    None
                } else {
                    Some((h.0 as usize, *shape))
                }
            })
            .collect()
    });
    let want = hcursor.0 as usize;
    table.iter().find(|(h, _)| *h == want).map(|(_, s)| *s)
}

/// 把 Windows 光标的 AND/XOR 掩码（和可选彩色位图）合成为 RGBA。
///
/// 纯函数、不碰 Windows API，方便单测钉住两条防黑块规则（v0.5.8）：
///
/// 1. **彩色光标**：只要有任何一个像素带 alpha，就完全信任 alpha，`a == 0`
///    的像素保持透明。只有整个 alpha 通道全 0 的老式光标才退回用 AND 掩码
///    判断透明。原实现逐像素判断 `a != 0`，于是 Blender 切刀工具那种
///    "有 alpha、透明区 a=0、AND 掩码全 0" 的彩色光标，透明区被填成
///    不透明的黑色 (RGB=0) —— 就是客户端上看到的黑块。
///
/// 2. **单色光标的反色像素**（AND=1 XOR=1，I-beam 那种）：画成白色，不再
///    描一圈黑边。原实现给每个反色像素的 3×3 邻域补不透明黑像素当描边，
///    Blender 深色界面上光标反色像素密集，那圈黑边连起来就是黑块。
///    光标自身的纯黑像素（AND=0 XOR=0）是形状的一部分，保留。
///
/// `color` 是 32bpp 的 BGRA 行；`mask` 是 1bpp，彩色光标只有 h 行，
/// 单色光标有 2h 行（上半 AND、下半 XOR）。
fn compose_cursor_rgba(w: i32, h: i32, mask: &[u8], color: Option<&[u8]>) -> Vec<u8> {
    let stride = ((w + 31) / 32) * 4;
    let mask_bit = |x: i32, y: i32| -> bool {
        let idx = (y * stride + x / 8) as usize;
        match mask.get(idx) {
            Some(&byte) => (byte >> (7 - (x % 8))) & 1 == 1,
            None => false,
        }
    };
    // alpha 通道是否真的携带信息。全 0 = 老式掩码光标，透明只能靠 AND 掩码。
    let alpha_live = color.map_or(false, |c| c.chunks_exact(4).any(|p| p[3] != 0));

    let mut rgba = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let and_set = mask_bit(x, y);
            if let Some(c) = color {
                // BGRA -> RGBA
                let (b, g, r, a) = (c[i], c[i + 1], c[i + 2], c[i + 3]);
                rgba[i] = r;
                rgba[i + 1] = g;
                rgba[i + 2] = b;
                rgba[i + 3] = if alpha_live {
                    a
                } else if and_set {
                    0
                } else {
                    255
                };
            } else {
                let xor_set = mask_bit(x, h + y);
                match (and_set, xor_set) {
                    // AND=0 XOR=0 是光标自身的黑色描边，保留。
                    (false, false) => rgba[i + 3] = 255,
                    (false, true)
                    | (true, true) => {
                        // AND=0 XOR=1 是白；AND=1 XOR=1 是屏幕反色，这里
                        // 近似成白但不描黑边（v0.5.8）。
                        rgba[i] = 255;
                        rgba[i + 1] = 255;
                        rgba[i + 2] = 255;
                        rgba[i + 3] = 255;
                    }
                    // AND=1 XOR=0 保留屏幕，透明。
                    (true, false) => {}
                }
            }
        }
    }
    rgba
}

/// Reads the bitmap behind a cursor handle.
///
/// Windows stores a cursor one of two ways and only says which by whether
/// `ICONINFO.hbmColor` is null: a 32-bit colour bitmap with an alpha channel,
/// or two 1-bit masks (AND on top, XOR below). Both are handled, and the
/// result is cropped to its visible pixels - the standard arrow is 32x32 with
/// wide transparent margins, and sending the margins would make the viewer
/// scale the arrow to the wrong size (v0.3.33).
fn cursor_shape(hcursor: HCURSOR) -> Option<CursorImage> {
    if hcursor.is_invalid() {
        return None;
    }
    unsafe {
        let mut info = ICONINFO::default();
        if GetIconInfo(hcursor.into(), &mut info).is_err() {
            return None;
        }
        let result = shape_from_icon(&info);
        // GetIconInfo *creates* these two bitmaps; every shape change would
        // leak a GDI handle without this.
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
        result
    }
}

unsafe fn shape_from_icon(info: &ICONINFO) -> Option<CursorImage> {
    let has_color = !info.hbmColor.is_invalid();
    let mask = info.hbmMask;
    if mask.is_invalid() {
        return None;
    }
    let mut bm = BITMAP::default();
    let got = GetObjectW(
        mask.into(),
        std::mem::size_of::<BITMAP>() as i32,
        Some(&mut bm as *mut _ as *mut std::ffi::c_void),
    );
    if got == 0 {
        return None;
    }
    let w = bm.bmWidth;
    // A colour cursor's mask is one bitmap tall; a monochrome cursor's mask
    // holds both halves, so it is twice as tall.
    let h = if has_color { bm.bmHeight } else { bm.bmHeight / 2 };
    if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
        return None;
    }

    // The mask is read at its native 1 bit per pixel. Asking GetDIBits to
    // convert to 32 bpp goes through a palette whose entry order is not
    // guaranteed, and a monochrome cursor then read back as all-white (the
    // whole arrow vanished). Bits are unambiguous (v0.3.33).
    let mask_h = if has_color { h } else { h * 2 };
    let mask_pixels = read_bits(mask, w, mask_h, 1)?;
    // A colour cursor's pixels are 32 bpp with the same layout as the frame.
    let color_pixels = if has_color {
        read_bits(info.hbmColor, w, h, 32)
    } else {
        None
    };

    let rgba = compose_cursor_rgba(w, h, &mask_pixels, color_pixels.as_deref());
    let (rgba, cw, ch, hot_x, hot_y) = crop_to_visible(rgba, w, h, info.xHotspot, info.yHotspot)?;
    Some(CursorImage {
        width: cw as u32,
        height: ch as u32,
        hot_x: hot_x as u32,
        hot_y: hot_y as u32,
        rgba,
    })
}

/// A `BITMAPINFO` with room for a full 256-entry palette.
///
/// The bindings declare one `RGBQUAD`, but `GetDIBits` writes two entries for
/// a 1-bit bitmap - past the end of that array. The call then fails and no
/// cursor shape is ever produced, which is exactly what the first build did
/// (v0.3.33).
#[repr(C)]
struct BitmapInfo256 {
    header: BITMAPINFOHEADER,
    colors: [u32; 256],
}

/// Copies a bitmap out as top-down rows at [bpp] bits per pixel.
unsafe fn read_bits(hbm: HBITMAP, w: i32, h: i32, bpp: u16) -> Option<Vec<u8>> {
    if hbm.is_invalid() || w <= 0 || h <= 0 {
        return None;
    }
    let hdc = CreateCompatibleDC(None);
    if hdc.is_invalid() {
        return None;
    }
    let mut bmi = BitmapInfo256 {
        header: BITMAPINFOHEADER::default(),
        colors: [0; 256],
    };
    bmi.header.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.header.biWidth = w;
    // Negative height asks for a top-down bitmap, which is the row order the
    // rest of this file uses.
    bmi.header.biHeight = -h;
    bmi.header.biPlanes = 1;
    bmi.header.biBitCount = bpp;
    bmi.header.biCompression = BI_RGB.0;
    let stride = if bpp == 1 {
        ((w + 31) / 32) * 4
    } else {
        w * 4
    };
    let mut buf = vec![0u8; (stride * h) as usize];
    let lines = GetDIBits(
        hdc,
        hbm,
        0,
        h as u32,
        Some(buf.as_mut_ptr() as *mut std::ffi::c_void),
        &mut bmi as *mut BitmapInfo256 as *mut BITMAPINFO,
        DIB_RGB_COLORS,
    );
    let _ = DeleteDC(hdc);
    if lines == 0 {
        None
    } else {
        Some(buf)
    }
}

/// Trims fully transparent borders and moves the hotspot with them.
fn crop_to_visible(
    rgba: Vec<u8>,
    w: i32,
    h: i32,
    hot_x: u32,
    hot_y: u32,
) -> Option<(Vec<u8>, i32, i32, i32, i32)> {
    let (mut l, mut t, mut r, mut b) = (w, h, -1, -1);
    for y in 0..h {
        for x in 0..w {
            if rgba[((y * w + x) * 4 + 3) as usize] != 0 {
                l = l.min(x);
                t = t.min(y);
                r = r.max(x);
                b = b.max(y);
            }
        }
    }
    if r < l || b < t {
        return None;
    }
    let cw = r - l + 1;
    let ch = b - t + 1;
    if cw == w && ch == h {
        return Some((rgba, w, h, hot_x as i32, hot_y as i32));
    }
    let mut out = vec![0u8; (cw * ch * 4) as usize];
    for y in 0..ch {
        let src = ((t + y) * w + l) * 4;
        let dst = (y * cw * 4) as usize;
        let n = (cw * 4) as usize;
        out[dst..dst + n].copy_from_slice(&rgba[src as usize..src as usize + n]);
    }
    let hx = (hot_x as i32 - l).clamp(0, cw - 1);
    let hy = (hot_y as i32 - t).clamp(0, ch - 1);
    Some((out, cw, ch, hx, hy))
}

/// Is the pointer on the monitor occupying `origin..origin+size`?
///
/// v0.8.6: Extendo is a dedicated second screen (paired with Sunshine), so the
/// cross-screen pointer was removed. A pointer that leaves this monitor is
/// simply hidden - no direction byte, no edge marker, no overshoot coordinates.
/// This stays a two-state question: on this screen, or not shown at all.
fn pointer_on(cursor: (i32, i32, bool), origin: (i32, i32), size: (i32, i32)) -> bool {
    let (x, y, visible) = cursor;
    if !visible || size.0 <= 0 || size.1 <= 0 {
        return false;
    }
    let (l, t) = origin;
    x >= l && y >= t && x < l + size.0 && y < t + size.1
}

/// `place` answer for "Windows is not showing a pointer anywhere".
const POINTER_HIDDEN: u8 = 5;

/// Kept as a thin wrapper so the push path and its log share one decision.
/// Only two answers now: HERE (draw the arrow) or POINTER_HIDDEN (draw nothing).
fn place(cursor: (i32, i32, bool), origin: (i32, i32), size: (i32, i32)) -> u8 {
    if pointer_on(cursor, origin, size) {
        away::HERE
    } else {
        POINTER_HIDDEN
    }
}

/// One word for a `place` answer, for the log lines.
fn describe(spot: u8) -> &'static str {
    if spot == POINTER_HIDDEN {
        "not shown"
    } else {
        "on this monitor"
    }
}

/// Desktop duplication excludes the mouse pointer, so draw it in.
/// Frames reach this point already turned into the desktop orientation, so the
/// sprite simply goes down in the picture the tablet shows.
///
/// `x`/`y` are the hotspot, exactly as the desktop reports them, and the sprite
/// is blended over the desktop with its own alpha. The GPU path composites the
/// same bitmap as a video-processor stream; one definition keeps the two
/// identical.
fn draw_cursor(frame: &mut Frame, sprite: &CursorSprite, x: i32, y: i32) {
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    let (sw, sh) = (sprite.width as i32, sprite.height as i32);
    let left = x - sprite.hot_x as i32;
    let top = y - sprite.hot_y as i32;
    for sy in 0..sh {
        let py = top + sy;
        if py < 0 || py >= fh {
            continue;
        }
        for sx in 0..sw {
            let px = left + sx;
            if px < 0 || px >= fw {
                continue;
            }
            let si = ((sy * sw + sx) * 4) as usize;
            let src = &sprite.bgra[si..si + 4];
            let a = src[3] as u32;
            if a == 0 {
                continue;
            }
            let di = ((py * fw + px) * 4) as usize;
            if a == 255 {
                frame.bgra[di..di + 4].copy_from_slice(src);
            } else {
                // Straight alpha over the desktop. A colour cursor with soft
                // edges (a themed one, or a 3D app's) has plenty of these.
                for c in 0..3 {
                    let dst = frame.bgra[di + c] as u32;
                    frame.bgra[di + c] = ((src[c] as u32 * a + dst * (255 - a)) / 255) as u8;
                }
                frame.bgra[di + 3] = 255;
            }
        }
    }
}

/// Turns the shape DXGI handed over into a BGRA bitmap ready to composite.
///
/// Returns `None` for an empty or absurd shape, so a driver bug leaves the
/// previous pointer in place instead of painting garbage.
fn pointer_sprite(
    buf: &[u8],
    info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    serial: u64,
) -> Option<CursorSprite> {
    let (width, height) = (info.Width as usize, info.Height as usize);
    if width == 0 || height == 0 || width > 512 || height > 512 {
        return None;
    }
    let pitch = info.Pitch as usize;

    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 {
        if pitch < width * 4 || buf.len() < pitch * height {
            return None;
        }
        let mut bgra = vec![0u8; width * height * 4];
        for y in 0..height {
            let row = &buf[y * pitch..y * pitch + width * 4];
            bgra[y * width * 4..(y + 1) * width * 4].copy_from_slice(row);
        }
        // A colour cursor is BGRA with straight alpha; a very old one carries
        // no alpha at all and would come out invisible, so treat "no pixel is
        // opaque" as "every pixel is".
        if bgra.chunks_exact(4).all(|p| p[3] == 0) {
            for p in bgra.chunks_exact_mut(4) {
                p[3] = 255;
            }
        }
        return Some(CursorSprite {
            width: width as u32,
            height: height as u32,
            hot_x: info.HotSpot.x.max(0) as u32,
            hot_y: info.HotSpot.y.max(0) as u32,
            bgra: Arc::new(bgra),
            serial,
        });
    }

    if info.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
        if pitch < width * 4 || buf.len() < pitch * height {
            return None;
        }
        let mut bgra = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let si = y * pitch + x * 4;
                let di = (y * width + x) * 4;
                let pixel = &buf[si..si + 4];
                match pixel[3] {
                    // Alpha 0 means "copy these pixels as they are".
                    0 => {
                        bgra[di..di + 3].copy_from_slice(&pixel[..3]);
                        bgra[di + 3] = 255;
                    }
                    // Alpha 0xFF means "invert the screen here". A single
                    // alpha-blended stream cannot invert, so this becomes white
                    // - the same approximation the monochrome path makes.
                    _ => bgra[di..di + 4].copy_from_slice(&[255, 255, 255, 255]),
                }
            }
        }
        return Some(CursorSprite {
            width: width as u32,
            height: height as u32,
            hot_x: info.HotSpot.x.max(0) as u32,
            hot_y: info.HotSpot.y.max(0) as u32,
            bgra: Arc::new(bgra),
            serial,
        });
    }

    if info.Type != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
        return None;
    }
    // Monochrome: the buffer holds two masks, AND on top and XOR below, each
    // `height / 2` rows tall at one bit per pixel.
    let height = height / 2;
    if height == 0 || pitch == 0 || buf.len() < pitch * height * 2 {
        return None;
    }
    let mut bgra = vec![0u8; width * height * 4];
    let bit = |row: &[u8], x: usize| -> bool { row[x / 8] >> (7 - (x % 8)) & 1 == 1 };
    for y in 0..height {
        let and_row = &buf[y * pitch..(y + 1) * pitch];
        let xor_row = &buf[(height + y) * pitch..(height + y + 1) * pitch];
        for x in 0..width {
            let di = (y * width + x) * 4;
            let pixel = match (bit(and_row, x), bit(xor_row, x)) {
                // Both clear: the cursor's own black outline.
                (false, false) => [0, 0, 0, 255],
                // White, and "invert the screen" - white is the readable
                // approximation of an inversion (v0.5.8).
                (false, true) | (true, true) => [255, 255, 255, 255],
                // AND set, XOR clear: the desktop shows through.
                (true, false) => [0, 0, 0, 0],
            };
            bgra[di..di + 4].copy_from_slice(&pixel);
        }
    }
    Some(CursorSprite {
        width: width as u32,
        height: height as u32,
        hot_x: info.HotSpot.x.max(0) as u32,
        hot_y: info.HotSpot.y.max(0) as u32,
        bgra: Arc::new(bgra),
        serial,
    })
}

/// A GDI-read cursor (`CursorImage` is RGBA for the wire format) as a sprite.
fn sprite_from_image(image: &CursorImage, serial: u64) -> CursorSprite {
    let mut bgra = image.rgba.clone();
    for p in bgra.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    CursorSprite {
        width: image.width,
        height: image.height,
        hot_x: image.hot_x,
        hot_y: image.hot_y,
        bgra: Arc::new(bgra),
        serial,
    }
}

/// Turns a captured surface into the desktop orientation Windows shows.
///
/// Desktop Duplication hands out the surface in the panel's native
/// orientation and expects the caller to turn it by its `DXGI_MODE_ROTATION`
/// value; without this a portrait monitor is streamed lying on its side.
/// `rotation`: 1 = none, 2 = 90°, 3 = 180°, 4 = 270° (clockwise).
fn rotate_frame(frame: Frame, rotation: u32) -> Frame {
    if rotation < 2 || rotation > 4 {
        return frame;
    }
    let (sw, sh) = (frame.width as usize, frame.height as usize);
    let (dw, dh) = match rotation {
        2 | 4 => (sh, sw),
        _ => (sw, sh),
    };
    let mut out = vec![0u8; dw * dh * 4];
    let src = &frame.bgra;
    out.par_chunks_mut(dw * 4).enumerate().for_each(|(y, row)| {
        for x in 0..dw {
            let (sx, sy) = match rotation {
                2 => (y, sh - 1 - x),
                3 => (sw - 1 - x, sh - 1 - y),
                _ => (sw - 1 - y, x),
            };
            let si = (sy * sw + sx) * 4;
            row[x * 4..x * 4 + 4].copy_from_slice(&src[si..si + 4]);
        }
    });
    Frame {
        width: dw as u32,
        height: dh as u32,
        bgra: out,
        gpu: None,
    }
}

/// Maps touches on the phone to real Windows touch input (so pages scroll
/// with inertia and two fingers pinch, like a tablet). If injection isn't
/// available (some sessions refuse it), falls back to mouse emulation: the
/// first finger becomes a left-button drag.
struct MouseInput {
    rect: Arc<Mutex<RECT>>,
    pressed: bool,
    /// Sub-pixel remainder of relative motion and scrolling.
    carry: (f32, f32),
    scroll_carry: (f32, f32),
    /// True after InitializeTouchInjection succeeded.
    touch_ready: bool,
    /// Set when injection keeps failing; touch maps to mouse until the
    /// cooldown expires, then native injection is tried again. Permanent
    /// fallback here is wrong: a single bad touch sequence (a stray UP or a
    /// reconnect) can trip 32 failures in a row, and the rest of the session
    /// then scrolls like a mouse drag instead of a finger.
    touch_broken_until: Option<Instant>,
    /// Consecutive injection failures before we cool down on touch.
    touch_fails: u32,
    /// App contact id → injection slot (0..TOUCH_SLOTS). Android's pointer
    /// ids are arbitrary ints; InjectTouchInput only accepts ids below the
    /// registered max count, so we hand out free slots ourselves.
    touch_map: Vec<(u8, u32)>,
    /// 每个注入槽位最后一次落点；抬手指时要报坐标，Windows 不接受没有位置的 UP。
    touch_pos: Vec<(u32, i32, i32)>,
    /// 还按着的键（X11 keysym，按下顺序）。观看端崩溃时收不到 keyup，
    /// 会话结束靠这张账本补 up（v0.8.7）。
    keys_down: Vec<u32>,
    /// 还按着的鼠标键，bit0 左 / bit1 右 / bit2 中；同样为了补 up。
    buttons_down: u8,
    /// 会话已收尾：迟到的报文不再注入，否则刚补的 keyup 又会被按回去。
    closed: bool,
}

/// `buttons_down` 的三个位。
const BTN_LEFT: u8 = 1;
const BTN_RIGHT: u8 = 2;
const BTN_MIDDLE: u8 = 4;

/// Max simultaneous touch contacts registered with InitializeTouchInjection.
const TOUCH_SLOTS: u32 = 10;

impl MouseInput {
    fn send_mouse(&self, dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }

    /// Absolute move to (x, y) in 0..1 of the streamed monitor.
    fn move_to(&self, x: f32, y: f32, extra: MOUSE_EVENT_FLAGS) {
        let r = *self.rect.lock().unwrap();
        let px = r.left as f32 + x * (r.right - r.left - 1) as f32;
        let py = r.top as f32 + y * (r.bottom - r.top - 1) as f32;
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN) as f32,
                GetSystemMetrics(SM_YVIRTUALSCREEN) as f32,
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2) as f32,
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2) as f32,
            )
        };
        self.send_mouse(
            ((px - vx) * 65535.0 / (vw - 1.0)) as i32,
            ((py - vy) * 65535.0 / (vh - 1.0)) as i32,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | extra,
        );
    }

    /// Normalized (x, y) in 0..1 of the streamed monitor -> desktop pixels.
    fn screen_px(&self, x: f32, y: f32) -> (i32, i32) {
        let r = *self.rect.lock().unwrap();
        let px = r.left as f32 + x * (r.right - r.left - 1) as f32;
        let py = r.top as f32 + y * (r.bottom - r.top - 1) as f32;
        (px.round() as i32, py.round() as i32)
    }

    /// Old behaviour: first finger = left-button drag (works everywhere but
    /// does not scroll pages like a tablet).
    fn touch_as_mouse(&mut self, t: Touch) {
        if t.id != 0 {
            return;
        }
        let button = match t.action {
            TouchAction::Down if !self.pressed => {
                self.pressed = true;
                MOUSEEVENTF_LEFTDOWN
            }
            TouchAction::Up | TouchAction::Cancel if self.pressed => {
                self.pressed = false;
                MOUSEEVENTF_LEFTUP
            }
            _ => Default::default(),
        };
        self.move_to(t.x, t.y, button);
    }

    /// Injects the finger as a native Windows touch contact: pages scroll
    /// with inertia, lists pan, two fingers pinch. Falls back to mouse
    /// emulation when the session refuses touch injection.
    fn touch_input(&mut self, t: Touch) {
        // A cooldown, never a permanent fallback: retry native touch after a
        // pause so one bad burst doesn't cost the whole session its scrolling.
        if let Some(until) = self.touch_broken_until {
            if Instant::now() < until {
                self.touch_as_mouse(t);
                return;
            }
            // Cooldown over: drop the stale contact map and start clean.
            self.touch_broken_until = None;
            self.touch_fails = 0;
            self.touch_ready = false;
            self.touch_map.clear();
            self.touch_pos.clear();
            log::info!("retrying native touch injection after cooldown");
        }
        if !self.touch_ready {
            match unsafe { InitializeTouchInjection(TOUCH_SLOTS, TOUCH_FEEDBACK_NONE) } {
                Ok(()) => self.touch_ready = true,
                Err(e) => {
                    log::warn!("touch injection unavailable ({e}); using mouse emulation");
                    self.touch_broken_until = Some(Instant::now() + Duration::from_secs(2));
                    self.touch_as_mouse(t);
                    return;
                }
            }
        }
        let (px, py) = self.screen_px(t.x, t.y);
        match t.action {
            TouchAction::Down => {
                if self.touch_map.iter().any(|(id, _)| *id == t.id) {
                    return; // already down; ignore duplicate
                }
                let Some(slot) = self.free_slot() else {
                    return; // more fingers than slots: drop the extra
                };
                self.touch_map.push((t.id, slot));
                self.inject_touch(slot, px, py, POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, t.id == 0);
            }
            TouchAction::Move => {
                let Some(slot) = self.slot_of(t.id) else {
                    // Missed the down (e.g. reconnect): synthesize one.
                    let Some(slot) = self.free_slot() else { return };
                    self.touch_map.push((t.id, slot));
                    self.inject_touch(slot, px, py, POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, t.id == 0);
                    return;
                };
                self.inject_touch(slot, px, py, POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT, t.id == 0);
            }
            TouchAction::Up | TouchAction::Cancel => {
                let Some(slot) = self.slot_of(t.id) else {
                    return;
                };
                self.touch_map.retain(|(id, _)| *id != t.id);
                self.inject_touch(slot, px, py, POINTER_FLAG_UP, t.id == 0);
                // 手指已经抬起，落点不用再记（inject_touch 刚才又写了一遍）。
                self.touch_pos.retain(|(s, _, _)| *s != slot);
            }
        }
    }

    fn free_slot(&self) -> Option<u32> {
        (0..TOUCH_SLOTS).find(|s| !self.touch_map.iter().any(|(_, slot)| slot == s))
    }

    fn slot_of(&self, id: u8) -> Option<u32> {
        self.touch_map.iter().find(|(a, _)| *a == id).map(|(_, slot)| *slot)
    }

    fn inject_touch(&mut self, id: u32, px: i32, py: i32, flags: POINTER_FLAGS, primary: bool) {
        let mut flags = flags;
        if primary {
            flags |= POINTER_FLAG_PRIMARY;
        }
        // 记下落点：会话结束时补 UP 要报坐标，而那时已经拿不到手指位置了。
        match self.touch_pos.iter_mut().find(|(slot, _, _)| *slot == id) {
            Some(pos) => {
                pos.1 = px;
                pos.2 = py;
            }
            None => self.touch_pos.push((id, px, py)),
        }
        // InjectTouchInput rejects contacts whose `time` is 0; give each
        // event a real millisecond timestamp so the OS can order them.
        let now = unsafe { GetTickCount() };
        let info = POINTER_TOUCH_INFO {
            pointerInfo: POINTER_INFO {
                pointerType: PT_TOUCH,
                pointerId: id,
                frameId: now, // contacts in the same frame share one id
                pointerFlags: flags,
                ptPixelLocation: POINT { x: px, y: py },
                dwTime: now,
                ..Default::default()
            },
            // touchMask 0: no contact area/pressure needed for this purpose.
            touchFlags: 0,
            touchMask: 0,
            ..Default::default()
        };
        if let Err(e) = unsafe { InjectTouchInput(&[info]) } {
            // A stray error (order violation) is recoverable; repeated ones
            // mean the session refuses injection entirely.
            log::debug!("InjectTouchInput failed: {e}");
            self.touch_fails += 1;
            if self.touch_fails >= 32 {
                self.touch_broken_until = Some(Instant::now() + Duration::from_secs(2));
                self.touch_map.clear();
                self.touch_pos.clear();
                log::warn!(
                    "touch injection keeps failing; using mouse emulation for 2s, then retrying"
                );
            }
        } else {
            self.touch_fails = 0;
        }
    }
}

impl InputSink for MouseInput {
    fn touch(&mut self, t: Touch) {
        if self.closed {
            return;
        }
        self.touch_input(t);
    }

    fn mouse(&mut self, event: MouseEvent) {
        if self.closed {
            return;
        }
        match event {
            MouseEvent::MoveTo { x, y } => self.move_to(x, y, Default::default()),
            MouseEvent::MoveBy { dx, dy } => {
                let (fx, fy) = (dx + self.carry.0, dy + self.carry.1);
                let (ix, iy) = (fx.trunc(), fy.trunc());
                self.carry = (fx - ix, fy - iy);
                if ix != 0.0 || iy != 0.0 {
                    self.send_mouse(ix as i32, iy as i32, 0, MOUSEEVENTF_MOVE);
                }
            }
            MouseEvent::Button { button, pressed } => {
                let bit = match button {
                    MouseButton::Left => BTN_LEFT,
                    MouseButton::Right => BTN_RIGHT,
                    MouseButton::Middle => BTN_MIDDLE,
                };
                note_button(&mut self.buttons_down, bit, pressed);
                let flags = match (button, pressed) {
                    (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
                    (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
                    (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
                    (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
                    (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
                };
                self.send_mouse(0, 0, 0, flags);
            }
            MouseEvent::Scroll { dx, dy, .. } => {
                // One wheel notch (120) per ~40 px of finger travel.
                const PX_PER_NOTCH: f32 = 40.0;
                let sx = dx * 120.0 / PX_PER_NOTCH + self.scroll_carry.0;
                let sy = dy * 120.0 / PX_PER_NOTCH + self.scroll_carry.1;
                let (ix, iy) = (sx.trunc(), sy.trunc());
                self.scroll_carry = (sx - ix, sy - iy);
                if iy != 0.0 {
                    // Windows wheel is positive away from the user.
                    self.send_mouse(0, 0, -(iy as i32), MOUSEEVENTF_WHEEL);
                }
                if ix != 0.0 {
                    self.send_mouse(0, 0, ix as i32, MOUSEEVENTF_HWHEEL);
                }
            }
        }
    }

    fn key(&mut self, keysym: u32, pressed: bool) {
        if self.closed {
            return;
        }
        note_key(&mut self.keys_down, keysym, pressed);
        self.send_key(keysym, pressed);
    }

    fn release_all(&mut self) {
        // 先把闸门关上：补 up 之后还有迟到报文进来，等于又按住一次。
        self.closed = true;
        // 倒序松开：后按的先放开，免得 Ctrl 还没放开就把下一个键送成了
        // 组合键（对话框里会多弹一个快捷键出来）。
        for keysym in std::mem::take(&mut self.keys_down).into_iter().rev() {
            self.send_key(keysym, false);
        }
        let buttons = std::mem::take(&mut self.buttons_down);
        for (bit, up) in [
            (BTN_LEFT, MOUSEEVENTF_LEFTUP),
            (BTN_RIGHT, MOUSEEVENTF_RIGHTUP),
            (BTN_MIDDLE, MOUSEEVENTF_MIDDLEUP),
        ] {
            if buttons & bit != 0 {
                self.send_mouse(0, 0, 0, up);
            }
        }
        // 触摸模式走的是自绘的左键拖动，也要抬起来，否则回到桌面就是一路拖选。
        if self.pressed {
            self.pressed = false;
            self.send_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP);
        }
        // 真正的手指接触：不抬掉的话 Windows 认为手指一直压在屏幕上，
        // 之后的点击全被当成拖动（只剩重启能恢复）。
        for (slot, x, y) in std::mem::take(&mut self.touch_pos) {
            self.inject_touch(slot, x, y, POINTER_FLAG_UP, false);
        }
        self.touch_map.clear();
        self.touch_fails = 0;
        self.touch_broken_until = None;
    }
}

impl MouseInput {
    /// 真正把一次按键交给 SendInput。和记账分开：补 up 时走这里，不必再动
    /// 账本（`release_all` 已经把账本清空了）。
    fn send_key(&self, keysym: u32, pressed: bool) {
        let up = if pressed {
            Default::default()
        } else {
            KEYEVENTF_KEYUP
        };
        let input = match keysym_to_vk(keysym) {
            Some(vk) => {
                // 带上硬件扫描码：Adobe / 游戏 / 低级钩子会校验 scan code，
                // wScan=0 被当成软件合成事件直接忽略。
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
                KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: up,
                    time: 0,
                    dwExtraInfo: 0,
                }
            }
            None => {
                let cp = if keysym >= 0x0100_0000 {
                    keysym - 0x0100_0000
                } else {
                    keysym
                };
                let Some(ch) = char::from_u32(cp) else { return };
                let mut utf16 = [0u16; 2];
                let unit = ch.encode_utf16(&mut utf16)[0];
                KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | up,
                    time: 0,
                    dwExtraInfo: 0,
                }
            }
        };
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: input },
        };
        unsafe {
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        }
    }
}

/// Virtual-key code for X11 keysyms that aren't plain text.
fn keysym_to_vk(keysym: u32) -> Option<u16> {
    Some(match keysym {
        0xff08 => 0x08,                                     // BackSpace
        0xff09 => 0x09,                                     // Tab
        0xff0d => 0x0d,                                     // Return
        0x20 => 0x20,                                       // Space (VK_SPACE)
        0xff1b => 0x1b,                                     // Escape
        0xffff => 0x2e,                                     // Delete
        0xff50 => 0x24,                                     // Home
        0xff51 => 0x25,                                     // Left
        0xff52 => 0x26,                                     // Up
        0xff53 => 0x27,                                     // Right
        0xff54 => 0x28,                                     // Down
        0xff55 => 0x21,                                     // Page Up
        0xff56 => 0x22,                                     // Page Down
        0xff57 => 0x23,                                     // End
        0xff63 => 0x2d,                                     // Insert
        0xffe1 | 0xffe2 => 0x10,                            // Shift
        0xffe3 | 0xffe4 => 0x11,                            // Control
        0xffe9 | 0xffea => 0x12,                            // Alt
        0xffeb | 0xffec => 0x5b,                            // Super -> Windows key
        0xffbe..=0xffc9 => 0x70 + (keysym - 0xffbe) as u16, // F1-F12
        // Letters and digits as virtual keys, so Ctrl+C etc. work.
        0x61..=0x7a => (keysym - 0x20) as u16,
        0x41..=0x5a | 0x30..=0x39 => keysym as u16,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{compose_cursor_rgba, draw_cursor, pointer_sprite, Frame};
    use super::{
        DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR,
        DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME, POINT,
    };
    use std::sync::Arc;

    fn set_bit(mask: &mut [u8], stride: i32, x: i32, y: i32, on: bool) {
        let idx = (y * stride + x / 8) as usize;
        let bit = 7 - (x % 8);
        if on {
            mask[idx] |= 1 << bit;
        } else {
            mask[idx] &= !(1 << bit);
        }
    }

    /// Blender 切刀光标那种"有 alpha、透明区 a=0、AND 掩码全 0"的彩色光标：
    /// 透明像素必须保持透明，不能被涂成不透明黑（v0.5.8 黑块的根因）。
    #[test]
    fn colour_cursor_alpha_zero_stays_transparent() {
        let (w, h) = (2, 2);
        let mask = vec![0u8; 8]; // 2 rows * stride 4, all AND=0
        // BGRA: pixel 0 opaque red (a=255), the other three fully transparent.
        let color = vec![
            200, 100, 50, 255, // (0,0) R=50 G=100 B=200 A=255
            0, 0, 0, 0, // (1,0) transparent
            0, 0, 0, 0, // (0,1) transparent
            0, 0, 0, 0, // (1,1) transparent
        ];
        let rgba = compose_cursor_rgba(w, h, &mask, Some(&color));
        assert_eq!(&rgba[0..4], &[50, 100, 200, 255]);
        assert_eq!(&rgba[4..8], &[0, 0, 0, 0], "pixel (1,0) became a black block");
        assert_eq!(&rgba[8..12], &[0, 0, 0, 0]);
        assert_eq!(&rgba[12..16], &[0, 0, 0, 0]);
    }

    /// 老式彩色光标的 alpha 通道全 0，透明只能靠 AND 掩码判断——回退路径要保住。
    #[test]
    fn legacy_colour_cursor_falls_back_to_and_mask() {
        let (w, h) = (2, 1);
        let stride = ((w + 31) / 32) * 4;
        let mut mask = vec![0u8; stride as usize];
        set_bit(&mut mask, stride, 0, 0, true); // pixel 0: AND=1 -> transparent
        let color = vec![
            10, 20, 30, 0, // (0,0) alpha=0, masked out
            40, 50, 60, 0, // (1,0) alpha=0, drawn
        ];
        let rgba = compose_cursor_rgba(w, h, &mask, Some(&color));
        assert_eq!(rgba[3], 0, "AND=1 pixel must be transparent");
        assert_eq!(rgba[7], 255, "AND=0 pixel must be opaque");
        assert_eq!(&rgba[4..7], &[60, 50, 40]); // BGRA -> RGBA
    }

    /// 单色光标的反色像素（AND=1 XOR=1）画成白色，但四邻不能被补成黑边——
    /// 旧实现给每个反色像素的 3×3 邻域补不透明黑，Blender 深色界面上连成黑块。
    #[test]
    fn monochrome_invert_pixel_has_no_black_outline() {
        let (w, h) = (3, 3);
        let stride = ((w + 31) / 32) * 4;
        let mut mask = vec![0u8; (stride * h * 2) as usize];
        // All AND bits = 1 (transparent), all XOR bits = 0.
        for y in 0..h {
            for x in 0..w {
                set_bit(&mut mask, stride, x, y, true);
            }
        }
        // Center becomes invert: AND=1 (already), XOR=1 in the lower half.
        set_bit(&mut mask, stride, 1, h + 1, true);

        let rgba = compose_cursor_rgba(w, h, &mask, None);
        let px = |x: i32, y: i32| {
            let i = ((y * w + x) * 4) as usize;
            [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
        };
        assert_eq!(px(1, 1), [255, 255, 255, 255], "invert pixel should be white");
        assert_eq!(px(0, 1), [0, 0, 0, 0], "left neighbour got a black outline");
        assert_eq!(px(2, 1), [0, 0, 0, 0], "right neighbour got a black outline");
        assert_eq!(px(1, 0), [0, 0, 0, 0], "top neighbour got a black outline");
        assert_eq!(px(1, 2), [0, 0, 0, 0], "bottom neighbour got a black outline");
    }

    fn shape_info(
        kind: u32,
        w: u32,
        h: u32,
        pitch: u32,
        hot: (i32, i32),
    ) -> DXGI_OUTDUPL_POINTER_SHAPE_INFO {
        DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: kind,
            Width: w,
            Height: h,
            Pitch: pitch,
            HotSpot: POINT { x: hot.0, y: hot.1 },
        }
    }

    /// 彩色光标（DXGI 的 COLOR 类型）本身就是 BGRA + alpha，一字节都不该改。
    #[test]
    fn dxgi_colour_shape_is_taken_as_is() {
        let buf = vec![10, 20, 30, 255, 40, 50, 60, 128];
        let info = shape_info(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32, 2, 1, 8, (1, 0));
        let sprite = pointer_sprite(&buf, &info, 7).expect("shape");
        assert_eq!((sprite.width, sprite.height), (2, 1));
        assert_eq!((sprite.hot_x, sprite.hot_y), (1, 0));
        assert_eq!(sprite.serial, 7);
        assert_eq!(&sprite.bgra[..], &buf[..], "pixels must survive untouched");
    }

    /// 没有 alpha 的老式彩色光标整块是透明的，得当成不透明，否则指针消失。
    #[test]
    fn dxgi_colour_shape_without_alpha_becomes_opaque() {
        let buf = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let info = shape_info(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32, 2, 1, 8, (0, 0));
        let sprite = pointer_sprite(&buf, &info, 1).expect("shape");
        assert!(sprite.bgra.chunks_exact(4).all(|p| p[3] == 255));
    }

    /// MASKED_COLOR：alpha 0 = 原样不透明，alpha 0xFF = 反色（这里近似成白）。
    #[test]
    fn dxgi_masked_colour_shape_maps_alpha() {
        let buf = vec![10, 20, 30, 0, 10, 20, 30, 255];
        let info = shape_info(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32,
            2,
            1,
            8,
            (0, 0),
        );
        let sprite = pointer_sprite(&buf, &info, 1).expect("shape");
        assert_eq!(&sprite.bgra[0..4], &[10, 20, 30, 255]);
        assert_eq!(&sprite.bgra[4..8], &[255, 255, 255, 255]);
    }

    /// 单色光标：AND 在上、XOR 在下，`Height` 是可见高度的两倍。
    #[test]
    fn dxgi_monochrome_shape_maps_masks() {
        let mut buf = vec![0u8; 4]; // pitch 1, 2 visible rows
        buf[0] = 0b0000_0000; // AND row 0: clear everywhere
        buf[2] = 0b1000_0001; // XOR row 0: both ends set -> white
        let info = shape_info(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            8,
            4,
            1,
            (0, 0),
        );
        let sprite = pointer_sprite(&buf, &info, 1).expect("shape");
        assert_eq!((sprite.width, sprite.height), (8, 2), "Height must halve");
        assert_eq!(&sprite.bgra[0..4], &[255, 255, 255, 255]);
        assert_eq!(&sprite.bgra[4..8], &[0, 0, 0, 255]);
        assert_eq!(&sprite.bgra[28..32], &[255, 255, 255, 255]);
    }

    /// AND=1 / XOR=0 的位置露出桌面：alpha 必须是 0，不能画成黑块。
    #[test]
    fn dxgi_monochrome_transparent_pixels_stay_clear() {
        let mut buf = vec![0u8; 4];
        buf[0] = 0b1111_1111;
        buf[1] = 0b1111_1111;
        buf[2] = 0b0000_0000;
        buf[3] = 0b0000_0000;
        let info = shape_info(
            DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32,
            8,
            4,
            1,
            (0, 0),
        );
        let sprite = pointer_sprite(&buf, &info, 1).expect("shape");
        assert!(sprite.bgra.chunks_exact(4).all(|p| p[3] == 0));
    }

    /// 空/超大的形状要拒绝，好让上一帧的指针留着而不是画出垃圾。
    #[test]
    fn dxgi_rejects_unusable_shapes() {
        let info = shape_info(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32, 0, 0, 0, (0, 0));
        assert!(pointer_sprite(&[], &info, 1).is_none());
        let huge = shape_info(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32, 4096, 4096, 0, (0, 0));
        assert!(pointer_sprite(&[], &huge, 1).is_none());
        let unknown = shape_info(99, 2, 2, 8, (0, 0));
        assert!(pointer_sprite(&[0u8; 16], &unknown, 1).is_none());
    }

    /// CPU 合成：热点对齐位置，alpha 参与混色，透明像素不碰桌面。
    #[test]
    fn cpu_draw_blends_sprite_at_its_hotspot() {
        let mut frame = Frame {
            width: 4,
            height: 4,
            bgra: [0u8, 0, 255, 255].repeat(16), // solid blue
            gpu: None,
        };
        let sprite = crate::backend::CursorSprite {
            width: 3,
            height: 1,
            hot_x: 1,
            hot_y: 0,
            // white opaque, half-transparent white, fully transparent
            bgra: Arc::new(vec![255, 255, 255, 255, 255, 255, 255, 128, 9, 9, 9, 0]),
            serial: 1,
        };
        draw_cursor(&mut frame, &sprite, 2, 2);
        let px = |x: i32, y: i32| {
            let i = ((y * 4 + x) * 4) as usize;
            [frame.bgra[i], frame.bgra[i + 1], frame.bgra[i + 2], frame.bgra[i + 3]]
        };
        // Hotspot (2,2) with hot_x 1 puts the sprite's first pixel at x=1.
        assert_eq!(px(1, 2), [255, 255, 255, 255]);
        // Half white over blue: red and green lift, blue stays saturated.
        let half = px(2, 2);
        assert!((127..=129).contains(&half[0]), "half alpha red was {}", half[0]);
        assert!((127..=129).contains(&half[1]));
        assert_eq!(half[2], 255);
        // The clear pixel is never written at all.
        assert_eq!(px(3, 2), [0, 0, 255, 255]);
    }

    /// 跨屏取消（v0.8.6）：本屏内 = HERE，走出本屏 = HIDDEN，没有方向。
    ///
    /// Extendo 现在是 Sunshine 的专用副屏，指针走到边缘就停住/隐藏，不再报
    /// "去了隔壁屏"，也不再发越界坐标和贴边提示。
    #[test]
    fn pointer_place_is_here_or_hidden_only() {
        use super::{describe, place, POINTER_HIDDEN};
        use crate::backend::away;
        let origin = (0, 0);
        let size = (2560, 1440);
        let on = |x, y| place((x, y, true), origin, size);
        assert_eq!(on(0, 0), away::HERE);
        assert_eq!(on(2559, 1439), away::HERE);
        // 越过任意一条边都是隐藏，不再区分方向。
        assert_eq!(on(2560, 700), POINTER_HIDDEN);
        assert_eq!(on(2900, 700), POINTER_HIDDEN);
        assert_eq!(on(-1, 700), POINTER_HIDDEN);
        assert_eq!(on(700, 1440), POINTER_HIDDEN);
        assert_eq!(on(700, -30), POINTER_HIDDEN);
        // Windows 隐藏箭头时留下最后坐标：锁屏也要按隐藏处理。
        assert_eq!(place((100, 100, false), origin, size), POINTER_HIDDEN);
        assert_eq!(describe(away::HERE), "on this monitor");
        assert_eq!(describe(POINTER_HIDDEN), "not shown");
        // 同一个全局坐标对另一块屏仍按它自己的矩形判断，与方向无关。
        assert_eq!(place((2900, 700, true), (2560, 0), (1280, 800)), away::HERE);
        assert_eq!(place((100, 700, true), (2560, 0), (1280, 800)), POINTER_HIDDEN);
    }

    /// 接管时新会话要尽快拿到屏幕：前两秒每 250 ms 试一次，之后才慢下来。
    /// 旧会话现在被叫停后一个等待片内就放开 duplication，所以这个间隔直接
    /// 决定了用户看到多久的转圈。
    #[test]
    fn the_first_duplicate_attempts_come_before_a_second() {
        use super::dup_retry_pause;
        use std::time::Duration;
        assert_eq!(dup_retry_pause(1), Duration::from_millis(250));
        assert_eq!(dup_retry_pause(8), Duration::from_millis(250));
        // 两秒内总共试了八次，够旧会话收尾了。
        assert_eq!(dup_retry_pause(9), Duration::from_millis(1500));
        // 屏幕被别人长期占着时不该每 250 ms 去敲一次。
        assert_eq!(dup_retry_pause(1000), Duration::from_millis(1500));
    }
}
