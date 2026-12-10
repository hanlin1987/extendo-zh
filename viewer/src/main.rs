//! Extendo viewer: show an Extendo host's screen on this Windows PC or
//! laptop, turning it into a second monitor. The Android app's desktop twin.

// Release builds ship without a console window; debug builds keep it for logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod cursor;
mod decode;
mod gui;
mod headless;
mod hosts;
mod net;
mod protocol;
mod remote_input;
mod tls;
mod tls_client;
mod tray;

use std::io::Write;

fn main() -> eframe::Result {
    init_logging();
    install_panic_hook();
    // Test-only: flood mouse input like a constantly moving pointer does.
    if std::env::args().any(|a| a == "--stress") {
        crate::net::STRESS.store(true, std::sync::atomic::Ordering::Relaxed);
        log::warn!("--stress enabled: mouse input flood active");
    }
    // Test-only: headless loopback stream (used by the developer to verify
    // encoders and the input channel without opening a window).
    if let Some(arg) = std::env::args().find_map(|a| {
        a.strip_prefix("--auto-connect=")
            .map(str::to_string)
    }) {
        return headless::run(&arg);
    }
    let options = eframe::NativeOptions {
        // 登录窗口固定大小且不可缩放（v0.4.0）：界面按 900x620 设计，
        // 允许拉大只会让控件间距变样。串流时另切全屏，和这个尺寸无关。
        viewport: egui::ViewportBuilder::default()
            .with_title("Extendo 副屏")
            .with_inner_size([900.0, 620.0])
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };
    eframe::run_native(
        "Extendo 副屏",
        options,
        Box::new(|cc| {
            // 托盘先挂上：窗口哪怕第一帧就被收起来，也有地方点回来（v0.4.7）。
            crate::tray::start();
            Ok(Box::new(gui::App::new(cc)))
        }),
    )
}

/// Logs go to stderr (a console build) **and** to a file, because the release
/// exe is a GUI app: without a file, "连上没多久就断了" leaves the user with
/// nothing to send us. `RUST_LOG=debug` still raises the level.
fn init_logging() {
    let level = match std::env::var("RUST_LOG").unwrap_or_default() {
        s if s.contains("trace") => log::LevelFilter::Trace,
        s if s.contains("debug") => log::LevelFilter::Debug,
        s if s.contains("warn") => log::LevelFilter::Warn,
        s if s.contains("error") => log::LevelFilter::Error,
        _ => log::LevelFilter::Info,
    };
    let (file, path) = open_log_file();
    struct Logger {
        level: log::LevelFilter,
        file: std::sync::Mutex<Option<std::fs::File>>,
    }
    impl log::Log for Logger {
        fn enabled(&self, m: &log::Metadata) -> bool {
            if m.target().starts_with("extendo") || m.target().starts_with("viewer") {
                m.level() <= self.level
            } else {
                m.level() <= log::LevelFilter::Warn
            }
        }
        fn log(&self, record: &log::Record) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let secs = now.as_secs() % 86_400;
            let line = format!(
                "[{:02}:{:02}:{:02} {:5} {}] {}",
                secs / 3600,
                secs % 3600 / 60,
                secs % 60,
                record.level(),
                record.target(),
                record.args()
            );
            let _ = writeln!(std::io::stderr(), "{line}");
            if let Ok(mut slot) = self.file.lock() {
                if let Some(f) = slot.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
            }
        }
        fn flush(&self) {
            if let Ok(mut slot) = self.file.lock() {
                if let Some(f) = slot.as_mut() {
                    let _ = f.flush();
                }
            }
        }
    }
    let _ = log::set_boxed_logger(Box::new(Logger {
        level,
        file: std::sync::Mutex::new(file),
    }));
    log::set_max_level(level);
    match path {
        Some(path) => log::info!(
            "Extendo 观看端 {} 启动，日志写在 {}",
            env!("CARGO_PKG_VERSION"),
            path.display()
        ),
        None => log::warn!("无法创建日志目录，本次只往 stderr 输出"),
    }
}

/// Opens `%APPDATA%\extendo-viewer\viewer.log`, rotating at 2 MiB.
fn open_log_file() -> (Option<std::fs::File>, Option<std::path::PathBuf>) {
    const LIMIT: u64 = 2 * 1024 * 1024;
    let Some(dir) = dirs::config_dir() else { return (None, None) };
    let dir = dir.join("extendo-viewer");
    if std::fs::create_dir_all(&dir).is_err() {
        return (None, None);
    }
    let path = dir.join("viewer.log");
    if std::fs::metadata(&path).map(|m| m.len() > LIMIT).unwrap_or(false) {
        let old = dir.join("viewer.1.log");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(&path, &old);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    (file, Some(path))
}

/// release 版是 GUI 程序，没有控制台：一次 panic 只会让窗口凭空消失，
/// 用户能说的只有"连没多久就退出了"。这个钩子保证至少留下一行日志，
/// 里面有 panic 的位置和原因（v0.3.36）。
fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        let _ = log::logger().flush();
        previous(info);
    }));
}
