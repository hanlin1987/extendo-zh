// No console window for the GUI on Windows (--headless re-attaches one).
#![cfg_attr(windows, windows_subsystem = "windows")]

mod adb;
mod backend;
mod background;
mod clipboard;
mod desktop;
mod discovery;
mod encoder;
mod files;
#[cfg(windows)]
mod hw_encoder;
#[cfg(windows)]
mod gpu_convert;
#[cfg(windows)]
mod nvenc;
mod gui;
mod autostart;
mod logging;
mod mirror;
mod net_info;
mod protocol;
mod reed_solomon;
mod scale;
mod server;
mod state;
mod storage;
mod tls;
mod video_udp;

use anyhow::{bail, Context, Result};

use backend::Mode;
use state::{Settings, Shared};

const HELP: &str = "\
Use an Android phone or tablet as a second monitor over USB or WiFi.

Opens a window by default. Options given here override the saved
settings for this run.

Usage: extendo [OPTIONS]

Options:
      --headless           Run without a window (logs to the terminal)
      --background         Start with the window closed; Extendo keeps running in the tray
      --list               List monitors and exit
      --diag               Print what pointer placement depends on (rotation) and exit
      --enc-probe          Try building the hardware encoder at several sizes and exit
      --dup-test           Try holding several duplicators on the same output and exit
      --gpu-convert-test   Check that the GPU composites the pointer arrow into the picture, then exit
      --port <PORT>        TCP port the Android app connects to
      --mode <MODE>        extend: add a virtual monitor. mirror: show an existing monitor
      --monitor <MONITOR>  Monitor to capture: connector name on Linux (e.g. eDP-1),
                           index on Windows. See --list
      --fps <FPS>          Default frames per second
      --bitrate <MBIT>     Default video bitrate in Mbit/s
      --scale <SCALE>      Divide the device resolution by this (1.5 makes text bigger)
      --no-usb             Don't set up USB (adb reverse)
      --no-discovery       Don't accept WiFi connections
  -h, --help               Print help
  -V, --version            Print version
";

#[derive(Debug, Default)]
struct Args {
    headless: bool,
    background: bool,
    list: bool,
    diag: bool,
    rotate_test: bool,
    enc_probe: bool,
    dup_test: bool,
    gpu_convert_test: bool,
    nv12_bench: bool,
    port: Option<u16>,
    mode: Option<Mode>,
    monitor: Option<String>,
    fps: Option<u32>,
    bitrate: Option<u32>,
    scale: Option<f32>,
    no_usb: bool,
    no_discovery: bool,
    /// Test-only: UDP video/input for loopback peers (emulator NAT).
    udp_loopback: bool,
    /// Test-only: animated test pattern instead of the real screen.
    test_capture: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Args::default();
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) => (n.to_string(), Some(v.to_string())),
                None => (arg, None),
            };
            let mut value = || -> Result<String> {
                inline
                    .clone()
                    .or_else(|| it.next())
                    .with_context(|| format!("{name} needs a value"))
            };
            fn num<T: std::str::FromStr>(name: &str, v: String) -> Result<T> {
                v.parse().ok().with_context(|| format!("invalid value '{v}' for {name}"))
            }
            match name.as_str() {
                "--headless" => args.headless = true,
                "--background" => args.background = true,
                "--list" => args.list = true,
                "--diag" => args.diag = true,
                "--rotate-test" => args.rotate_test = true,
                "--enc-probe" => args.enc_probe = true,
                "--nv12-bench" => args.nv12_bench = true,
                "--dup-test" => args.dup_test = true,
                "--gpu-convert-test" => args.gpu_convert_test = true,
                "--no-usb" => args.no_usb = true,
                "--no-discovery" => args.no_discovery = true,
                "--udp-loopback" => args.udp_loopback = true,
                "--testsrc" => args.test_capture = true,
                "--port" => args.port = Some(num(&name, value()?)?),
                "--fps" => args.fps = Some(num(&name, value()?)?),
                "--bitrate" => args.bitrate = Some(num(&name, value()?)?),
                "--scale" => args.scale = Some(num(&name, value()?)?),
                "--monitor" => args.monitor = Some(value()?),
                "--mode" => {
                    args.mode = Some(match value()?.as_str() {
                        "extend" => Mode::Extend,
                        "mirror" => Mode::Mirror,
                        v => bail!("invalid value '{v}' for --mode (extend or mirror)"),
                    })
                }
                "-h" | "--help" => {
                    print!("{HELP}");
                    std::process::exit(0);
                }
                "-V" | "--version" => {
                    println!("extendo {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                _ => bail!("unexpected argument '{name}'; see --help"),
            }
        }
        if args.headless && args.background {
            bail!("--background can't be used with --headless");
        }
        Ok(args)
    }
}

fn main() -> Result<()> {
    let args = Args::parse()?;
    platform_init(args.headless || args.list || args.diag || args.enc_probe || args.dup_test || args.nv12_bench || args.gpu_convert_test);
    logging::init();
    // Windows can be set to draw only an outline while a window is dragged;
    // the remote picture then shows nothing moving until the mouse is
    // released. That setting is a per-user preference, so a machine that was
    // ever "optimised for performance" silently loses live window dragging.
    backend::ensure_live_window_drag();
    if args.list {
        for m in backend::list_monitors()? {
            println!("{m}");
        }
        return Ok(());
    }

    if args.diag {
        match backend::diagnose() {
            Some(lines) => {
                for line in lines? {
                    println!("{line}");
                }
            }
            None => println!("--diag is only useful on Windows"),
        }
        return Ok(());
    }

    if args.rotate_test {
        match backend::rotate_test() {
            Ok(_) => {}
            Err(e) => println!("rotate-test failed: {e:#}"),
        }
        return Ok(());
    }

    if args.enc_probe {
        probe_encoders();
        return Ok(());
    }

    if args.nv12_bench {
        bench_convert();
        return Ok(());
    }

    if args.dup_test {
        match backend::dup_test() {
            Some(lines) => {
                for line in lines? {
                    println!("{line}");
                }
            }
            None => println!("--dup-test is only useful on Windows"),
        }
        return Ok(());
    }

    if args.gpu_convert_test {
        gpu_convert_test()?;
        return Ok(());
    }

    // One copy runs at a time; starting Extendo again opens its window.
    if !args.headless {
        if let background::Instance::AlreadyRunning = background::claim(!args.background) {
            log::info!("Extendo is already running; opening its window");
            return Ok(());
        }
    }

    let disk = Settings::load();
    let mut settings = disk.clone();
    if let Some(v) = args.port {
        settings.port = v;
    }
    if let Some(v) = args.mode {
        settings.mode = v;
    }
    if args.monitor.is_some() {
        settings.monitor = args.monitor.clone();
    }
    if let Some(v) = args.fps {
        settings.fps = v;
    }
    if let Some(v) = args.bitrate {
        settings.bitrate_mbps = v;
    }
    if let Some(v) = args.scale {
        settings.scale = v;
    }
    if args.no_usb {
        settings.usb = false;
    }
    if args.udp_loopback {
        settings.udp_loopback = true;
    }
    if args.test_capture {
        settings.test_capture = true;
    }
    if args.no_discovery {
        settings.wifi = false;
    }
    let overridden = args.port.is_some()
        || args.mode.is_some()
        || args.monitor.is_some()
        || args.fps.is_some()
        || args.bitrate.is_some()
        || args.scale.is_some()
        || args.no_usb
        || args.no_discovery;
    if overridden {
        settings.on_disk = Some(Box::new(disk));
    }

    let shared = Shared::new(settings);
    logging::attach(shared.clone());
    // The portable exe gets renamed or moved between versions; keep a login
    // entry that is already on pointing at this copy instead of a dead path.
    background::refresh_start_at_login();
    server::start(shared.clone());
    mirror::detect(shared.clone());
    mirror::spawn_mdns(shared.clone());
    mirror::reconnect_saved(shared.clone());

    if !args.headless {
        return run_windowed(&shared, !args.background);
    }
    if let Some(err) = shared.status().server_error.clone() {
        anyhow::bail!(err);
    }
    loop {
        std::thread::park();
    }
}

/// Shows the window, and keeps serving tablets after it closes when
/// "Keep running in the background" is on.
fn run_windowed(shared: &std::sync::Arc<Shared>, mut show: bool) -> Result<()> {
    // Pairing requests can open the window, so WiFi tablets can still ask.
    shared
        .has_gui
        .store(true, std::sync::atomic::Ordering::Relaxed);
    background::start_tray();
    loop {
        if show {
            if let Err(e) = gui::run(shared.clone()) {
                log::error!("cannot open the window ({e})");
            }
            // Requests the closed window didn't get to are stale.
            let _ = background::take();
            if background::quit_requested() || !shared.settings().run_in_background {
                break;
            }
            if let Some(err) = shared.status().server_error.clone() {
                background::stop_tray();
                anyhow::bail!(err);
            }
            log::info!("window closed; Extendo keeps running in the background");
        }
        match background::wait() {
            background::Request::Show => show = true,
            background::Request::Quit => break,
        }
    }
    background::stop_tray();
    Ok(())
}

/// Hidden diagnostic (`--gpu-convert-test`): does this driver really composite
/// the pointer arrow as a second video-processor stream, and does it keep the
/// arrow's transparent pixels? Synthetic input, so it needs neither a desktop
/// nor NVENC — see `gpu_convert::selftest`.
fn gpu_convert_test() -> anyhow::Result<()> {
    #[cfg(not(windows))]
    println!("--gpu-convert-test is Windows only");
    #[cfg(windows)]
    println!("{}", crate::gpu_convert::selftest()?);
    Ok(())
}

/// Hidden diagnostic (`--nv12-bench`): what the BGRA→NV12 conversion costs per
/// frame at the sizes we actually stream. That number decides whether moving
/// the conversion onto the GPU is worth the plumbing, or whether async readback
/// is the better next step.
fn bench_convert() {
    use std::fmt::Write as _;

    let iters = 40;
    let mut out = String::new();
    for (w, h) in [(1280usize, 720usize), (1920, 1080), (2560, 1600)] {
        // A varying pattern rather than a constant fill: a uniform buffer lets
        // the CPU pipeline run faster than real screen content ever would.
        let bgra: Vec<u8> = (0..w * h * 4).map(|i| (i % 251) as u8).collect();
        let mut nv12 = Vec::new();
        // Warm up once so the one-off buffer growth isn't billed to the loop.
        crate::encoder::bgra_to_nv12_into(&bgra, w, h, &mut nv12);

        let started = std::time::Instant::now();
        for _ in 0..iters {
            crate::encoder::bgra_to_nv12_into(&bgra, w, h, &mut nv12);
        }
        let convert = started.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        // Reference point: a full-frame copy plus its allocation. That is what
        // the encoder used to pay before the clone was removed, so the two
        // numbers are directly comparable.
        let started = std::time::Instant::now();
        for _ in 0..iters {
            std::hint::black_box(bgra.clone());
        }
        let copy = started.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        let _ = writeln!(
            out,
            "{w}x{h}: convert {convert:.2} ms  copy {copy:.2} ms  nv12 {} KiB",
            nv12.len() / 1024
        );
    }

    // Full path: what the streaming loop actually pays per frame. `encode()`
    // takes NV12 that is already converted, so the gap between the two numbers
    // is the cost of getting BGRA into NVENC — GPU conversion when available.
    #[cfg(windows)]
    {
        use std::fmt::Write as _;

        let _ = writeln!(out, "\n-- streaming path (H.264) --");
        for (w, h) in [(1280u32, 720u32), (1920, 1080), (2560, 1600)] {
            match crate::nvenc::NvencEncoder::new(
                w,
                h,
                60,
                8_000_000,
                crate::hw_encoder::Codec::H264,
                None,
            ) {
                Ok(mut enc) => {
                    let (ew, eh) = enc.size();
                    let frame = crate::backend::Frame {
                        width: ew,
                        height: eh,
                        bgra: vec![0x5au8; (ew * eh * 4) as usize],
                        gpu: None,
                    };
                    let nv12 = vec![0x80u8; (ew * eh * 3 / 2) as usize];
                    // Warm up both paths so first-call setup isn't measured.
                    let _ = enc.encode_frame(&frame, true);
                    let _ = enc.encode(&nv12, true);

                    let started = std::time::Instant::now();
                    for _ in 0..iters {
                        let _ = enc.encode_frame(&frame, false);
                    }
                    let full = started.elapsed().as_secs_f64() * 1000.0 / iters as f64;

                    let started = std::time::Instant::now();
                    for _ in 0..iters {
                        let _ = enc.encode(&nv12, false);
                    }
                    let encode_only = started.elapsed().as_secs_f64() * 1000.0 / iters as f64;

                    let _ = writeln!(
                        out,
                        "{ew}x{eh}: frame->h264 {full:.2} ms  encode-only {encode_only:.2} ms  gpu={}",
                        if enc.gpu_active() { "on" } else { "off" }
                    );
                    let _ = writeln!(
                        out,
                        "{ew}x{eh}:   -> colour conversion costs {:.2} ms/frame",
                        full - encode_only
                    );
                }
                Err(e) => {
                    let _ = writeln!(out, "{w}x{h}: encoder unavailable ({e:#})");
                }
            }
        }
    }

    let _ = std::fs::write(std::env::temp_dir().join("extendo-nv12bench.txt"), &out);
    println!("{out}");
}

/// Hidden diagnostic (`--enc-probe`): can this machine build a hardware H.264
/// encoder right now, and at which stream sizes?
///
/// Written to a file rather than stdout: the Windows build has no console of
/// its own, so a launched probe would otherwise disappear without a trace.
#[cfg(windows)]
fn probe_encoders() {
    use std::fmt::Write as _;
    let mut out = String::new();
    // (width, height, fps): the portrait stream the tablet asks for first,
    // the same at 30, the landscape twin, a width padded to a multiple of 8,
    // the full monitor, and a size every encoder supports.
    for (w, h, fps) in [
        (1080u32, 1728u32, 60u32),
        (1080, 1728, 30),
        (1728, 1080, 60),
        (1088, 1728, 60),
        (1088, 1728, 30),
        (1200, 1920, 60),
        (1280, 720, 60),
    ] {
        let started = std::time::Instant::now();
        let line = match hw_encoder::HwEncoder::new(w, h, fps, 3_000_000, &[hw_encoder::Codec::H264]) {
            Ok(_) => format!("OK    {w}x{h}@{fps} in {} ms\n", started.elapsed().as_millis()),
            Err(e) => {
                let code = e
                    .chain()
                    .find_map(|c| c.downcast_ref::<windows::core::Error>())
                    .map(|w| format!("0x{:08X}", w.code().0))
                    .unwrap_or_else(|| "-".into());
                format!("FAIL  {w}x{h}@{fps} [{code}] {e:#}\n")
            }
        };
        let _ = out.write_str(&line);
        let _ = std::fs::write(probe_path(), &out);
    }
    // The question that decides whether hardware survives a reconnect: does
    // dropping an encoder give the session back? Three in a row, each dropped
    // before the next one is created.
    for i in 0..3 {
        match hw_encoder::HwEncoder::new(1080, 1728, 60, 3_000_000, &[hw_encoder::Codec::H264]) {
            Ok(enc) => {
                drop(enc);
                let _ = writeln!(out, "SEQ   #{i} OK (created, then dropped)");
            }
            Err(e) => {
                let _ = writeln!(out, "SEQ   #{i} FAIL after a drop: {e:#}");
                break;
            }
        }
        let _ = std::fs::write(probe_path(), &out);
    }

    // Second pass with the encoders alive at the same time: on a GeForce the
    // NVENC session budget is small (one on this Pascal card), and a leaked
    // session is the difference between "hardware works" and "software
    // forever".
    let mut held = Vec::new();
    for i in 0..3 {
        match hw_encoder::HwEncoder::new(1080, 1728, 60, 3_000_000, &[hw_encoder::Codec::H264]) {
            Ok(e) => {
                held.push(e);
                let _ = writeln!(out, "HOLD  #{} OK ({} alive)", i + 1, held.len());
            }
            Err(e) => {
                let _ = writeln!(out, "HOLD  #{} FAIL with {} alive: {e:#}", i + 1, held.len());
                break;
            }
        }
        let _ = std::fs::write(probe_path(), &out);
    }
    drop(held);
    let _ = std::fs::write(probe_path(), &out);

    // Direct NVENC FFI probe: AV1 first, then HEVC/H.264 fallbacks. This
    // exercises the same session path as a real stream without needing a
    // viewer attached.
    let _ = writeln!(out, "\n-- direct NVENC (AV1 first) --");
    for codec in [
        hw_encoder::Codec::Av1,
        hw_encoder::Codec::H265,
        hw_encoder::Codec::H264,
    ] {
        let name = match codec {
            hw_encoder::Codec::H264 => "H.264",
            hw_encoder::Codec::H265 => "H.265",
            hw_encoder::Codec::Av1 => "AV1",
        };
        let started = std::time::Instant::now();
        match crate::nvenc::NvencEncoder::new(1280, 720, 60, 3_000_000, codec, None) {
            Ok(mut enc) => {
                let (w, h) = enc.size();
                let nv12 = vec![0x80u8; (w * h * 3 / 2) as usize];
                let frame = match enc.encode(&nv12, true) {
                    Ok(data) => {
                        // Diagnostic: dump raw bitstream so the exact OBU /
                        // NAL layout can be inspected (temporary, probe only).
                        let tag = match codec {
                            hw_encoder::Codec::Av1 => "av1",
                            hw_encoder::Codec::H265 => "hevc",
                            _ => "h264",
                        };
                        let _ = std::fs::write(
                            std::env::temp_dir().join(format!("extendo-probe-{tag}.bin")),
                            &data,
                        );
                        format!("frame {} bytes", data.len())
                    }
                    Err(e) => format!("encode FAIL {e:#}"),
                };
                // Verify the in-place rate change the streaming loop now uses
                // on every viewer retune (a rebuild here is what caused the
                // stutter the user saw).
                let retune = enc.set_rate(60, 8_518_000);
                let mut enc = enc;
                let retune_frame = match enc.encode(&vec![0x80u8; enc.size().0 as usize * enc.size().1 as usize * 3 / 2], true) {
                    Ok(d) => format!("{} bytes", d.len()),
                    Err(e) => format!("FAIL {e:#}"),
                };
                // Exercise the GPU conversion path end to end (video-processor
                // blit, map the registered texture, encode). The `encode()`
                // calls above go through the CPU path and never touch it.
                let gpu = if enc.gpu_active() {
                    let (gw, gh) = enc.size();
                    let frame = crate::backend::Frame {
                        width: gw,
                        height: gh,
                        bgra: vec![0x5au8; (gw * gh * 4) as usize],
                        gpu: None,
                    };
                    let started = std::time::Instant::now();
                    let n = 10u32;
                    let mut ok = 0u32;
                    let mut bytes = 0usize;
                    let mut err = String::new();
                    for i in 0..n {
                        match enc.encode_frame(&frame, i == 0) {
                            Ok(d) => {
                                ok += 1;
                                bytes += d.len();
                            }
                            Err(e) => err = format!("{e:#}"),
                        }
                    }
                    if ok == n {
                        format!(
                            "gpu={:.2} ms/frame ({} bytes total)",
                            started.elapsed().as_secs_f64() * 1000.0 / n as f64,
                            bytes
                        )
                    } else {
                        format!("gpu FAIL after {ok} frames: {err}")
                    }
                } else {
                    "gpu=off".to_string()
                };
                let _ = writeln!(
                    out,
                    "NVENC{name}: {} in {} ms ({frame}); retune={retune} next={retune_frame}; {gpu}",
                    enc.name(),
                    started.elapsed().as_millis()
                );
            }
            Err(e) => {
                let _ = writeln!(out, "NVENC{name}: FAIL {e:#}");
            }
        }
        let _ = std::fs::write(probe_path(), &out);
    }
    println!("{out}");
}

#[cfg(windows)]
fn probe_path() -> std::path::PathBuf {
    std::env::temp_dir().join("extendo-encprobe.txt")
}

#[cfg(not(windows))]
fn probe_encoders() {}

#[cfg(windows)]
fn platform_init(console: bool) {    use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        if console {
            // Show output when started from a terminal.
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        // Real pixel coordinates for capture and input on scaled displays.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

#[cfg(not(windows))]
fn platform_init(_console: bool) {}
