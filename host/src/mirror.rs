//! Extendo Mirror: shows and controls a phone on the PC using scrcpy, over a
//! USB cable or WiFi (adb over TCP).

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crate::adb;
use crate::state::{AdbDevice, MirrorSettings, MdnsKind, MdnsService, Shared};

/// Port used for adb over WiFi.
const ADB_WIFI_PORT: u16 = 5555;

fn sessions() -> &'static Mutex<HashMap<String, Child>> {
    static SESSIONS: OnceLock<Mutex<HashMap<String, Child>>> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}

/// Finds a scrcpy that actually runs (a stale build can be missing its
/// libraries) and records it in the status. Runs in the background.
pub fn detect(shared: Arc<Shared>) {
    thread::spawn(move || {
        let found = find_scrcpy();
        match &found {
            Some((path, version)) => log::info!("Extendo Mirror: {version} at {}", path.display()),
            None => log::warn!(
                "Extendo Mirror unavailable: scrcpy not found (Linux: sudo apt install scrcpy)"
            ),
        }
        shared.update_status(|s| s.scrcpy = found);
    });
}

/// The engine shipped with Extendo, or a system scrcpy as a fallback.
fn find_scrcpy() -> Option<(PathBuf, String)> {
    let bundled = if cfg!(windows) {
        "extendo-mirror.exe"
    } else {
        "extendo-mirror"
    };
    let system = if cfg!(windows) {
        "scrcpy.exe"
    } else {
        "scrcpy"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("SMON_SCRCPY") {
        candidates.push(p.into());
    }
    if let Some(dir) = exe_dir() {
        // /usr/bin/extendo -> /usr/lib/extendo/; Windows: next to the .exe.
        candidates.push(dir.join("../lib/extendo").join(bundled));
        candidates.push(dir.join(bundled));
        // Running from the source tree.
        candidates.push(dir.join("../../packaging/mirror").join(bundled));
        candidates.push(dir.join(system));
    }
    // Distribution packages before hand-built copies in /usr/local, which
    // often break after ffmpeg upgrades.
    candidates.push(PathBuf::from("/usr/bin").join(system));
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(system)));
    }
    candidates.dedup();
    candidates
        .into_iter()
        .filter(|p| p.is_file())
        .find_map(|p| {
            let out = quiet(Command::new(&p)).arg("--version").output().ok()?;
            if !out.status.success() {
                log::debug!("ignoring broken mirror engine at {}", p.display());
                return None;
            }
            let version = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("scrcpy")
                // "scrcpy 3.3.4 <https://...>" -> "scrcpy 3.3.4"
                .split('<')
                .next()
                .unwrap_or("scrcpy")
                .trim()
                .to_string();
            Some((p, version))
        })
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(PathBuf::from)
}

/// Extendo's icon for the mirror window.
fn icon_path() -> Option<PathBuf> {
    let dir = exe_dir()?;
    [
        dir.join("../share/icons/hicolor/256x256/apps/extendo.png"),
        dir.join("extendo.png"),
        dir.join("../../../assets/extendo-256.png"),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

fn quiet(mut cmd: Command) -> Command {
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn args_for(device: &AdbDevice, m: &MirrorSettings, record_dir: &std::path::Path) -> Vec<String> {
    let mut a = vec![
        "-s".to_string(),
        device.serial.clone(),
        format!("--window-title=Extendo 镜像 · {}", device.model),
        format!("--video-bit-rate={}M", m.bitrate_mbps.max(1)),
        format!("--max-fps={}", m.max_fps.max(1)),
        // Alt or Super, so shortcuts don't clash with apps on the phone.
        "--shortcut-mod=lalt,lsuper".into(),
    ];
    if m.max_size > 0 {
        a.push(format!("--max-size={}", m.max_size));
    }
    if !m.audio {
        a.push("--no-audio".into());
    }
    if m.screen_off {
        a.push("--turn-screen-off".into());
    }
    if m.stay_awake {
        a.push("--stay-awake".into());
    }
    if m.show_touches {
        a.push("--show-touches".into());
    }
    if m.always_on_top {
        a.push("--always-on-top".into());
    }
    if m.fullscreen {
        a.push("--fullscreen".into());
    }
    if m.physical_keyboard {
        a.push("--keyboard=uhid".into());
    }
    if m.power_off_on_close {
        a.push("--power-off-on-close".into());
    }
    if m.camera {
        a.push("--video-source=camera".into());
        // Camera mode can't show touches or turn the screen off.
        a.retain(|x| x != "--turn-screen-off" && x != "--show-touches" && x != "--stay-awake");
    }
    if m.record {
        let _ = std::fs::create_dir_all(record_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = format!("Extendo Mirror {} {stamp}.mp4", device.model);
        a.push(format!("--record={}", record_dir.join(name).display()));
    }
    a
}

/// Opens a mirror window for `device`.
pub fn start(shared: Arc<Shared>, device: AdbDevice) {
    let Some((scrcpy, _)) = shared.status().scrcpy.clone() else {
        log::warn!("Extendo Mirror needs scrcpy");
        return;
    };
    if sessions().lock().unwrap().contains_key(&device.serial) {
        return;
    }
    let settings = shared.settings();
    let args = args_for(
        &device,
        &settings.mirror,
        &settings.save_dir.join("Recordings"),
    );
    let mut cmd = quiet(Command::new(&scrcpy));
    cmd.args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // scrcpy must use the same adb, or two adb servers fight over the phone.
    if let Some(adb) = shared.status().adb_path.clone() {
        cmd.env("ADB", adb);
    }
    // The bundled engine keeps its phone-side server next to it.
    if let Some(server) = scrcpy.parent().map(|d| d.join("scrcpy-server")) {
        if server.is_file() {
            cmd.env("SCRCPY_SERVER_PATH", server);
        }
    }
    // Show the window as part of Extendo: its icon, and grouped with the
    // Extendo app in the dock (matches StartupWMClass in extendo.desktop).
    if let Some(icon) = icon_path() {
        cmd.env("SCRCPY_ICON_PATH", icon);
    }
    // The patched engine draws Back / Home / Recents under the phone.
    cmd.env(
        "EXTENDO_NAVBAR",
        if settings.mirror.navbar { "1" } else { "0" },
    );
    cmd.env("SDL_VIDEO_WAYLAND_WMCLASS", "extendo")
        .env("SDL_VIDEO_X11_WMCLASS", "extendo")
        .env("SDL_APP_NAME", "Extendo Mirror");
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log::warn!("cannot start scrcpy: {e}");
            return;
        }
    };
    log::info!("mirroring {} ({})", device.model, device.serial);
    let serial = device.serial.clone();
    for stream in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn std::io::Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        // Show scrcpy's errors in the activity log.
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let line = line.trim();
                if line.starts_with("ERROR") || line.starts_with("WARN") {
                    log::warn!("mirror: {line}");
                } else if !line.is_empty() {
                    log::debug!("mirror: {line}");
                }
            }
        });
    }
    sessions().lock().unwrap().insert(serial.clone(), child);
    shared.update_status(|s| s.mirroring.push(serial.clone()));

    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(500));
        let mut map = sessions().lock().unwrap();
        let finished = match map.get_mut(&serial) {
            Some(child) => !matches!(child.try_wait(), Ok(None)),
            None => true,
        };
        if finished {
            map.remove(&serial);
            drop(map);
            log::info!("mirror window for {serial} closed");
            shared.update_status(|s| s.mirroring.retain(|x| x != &serial));
            break;
        }
    });
}

pub fn stop(serial: &str) {
    if let Some(child) = sessions().lock().unwrap().get_mut(serial) {
        let _ = child.kill();
    }
    if let Some(mut shell) = shells().lock().unwrap().remove(serial) {
        let _ = shell.kill();
        let _ = shell.wait();
    }
}

/// Switches a USB-connected phone to adb over WiFi and connects to it, so
/// the cable can be unplugged.
pub fn enable_wifi(shared: Arc<Shared>, device: AdbDevice) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    thread::spawn(move || {
        let busy = |msg: &str| {
            let (msg, serial) = (msg.to_string(), device.serial.clone());
            shared.update_status(move |s| {
                s.mirror_busy.retain(|(x, _)| x != &serial);
                if !msg.is_empty() {
                    s.mirror_busy.push((serial, msg));
                }
            });
        };
        busy("正在查找手机的 WiFi 地址…");
        let ip = adb::run(
            &adb,
            &[
                "-s",
                &device.serial,
                "shell",
                "ip",
                "-f",
                "inet",
                "addr",
                "show",
                "wlan0",
            ],
        )
        .ok()
        .and_then(|out| {
            out.split_whitespace()
                .skip_while(|w| *w != "inet")
                .nth(1)
                .and_then(|cidr| cidr.split('/').next())
                .map(str::to_string)
        });
        let Some(ip) = ip else {
            log::warn!("{}: no WiFi address. Is the phone on WiFi?", device.model);
            busy("");
            return;
        };
        busy("正在开启 WiFi 调试…");
        if let Err(e) = adb::run(
            &adb,
            &["-s", &device.serial, "tcpip", &ADB_WIFI_PORT.to_string()],
        ) {
            log::warn!("{}: cannot enable WiFi debugging: {e}", device.model);
            busy("");
            return;
        }
        // adbd restarts in TCP mode.
        thread::sleep(Duration::from_secs(2));
        let address = format!("{ip}:{ADB_WIFI_PORT}");
        busy("正在通过 WiFi 连接…");
        connect_blocking(&shared, &adb, &address, None);
        busy("");
    });
}

/// Connects to a phone at `address` (ip or ip:port) over WiFi.
pub fn connect(shared: Arc<Shared>, address: String) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    let address = if address.contains(':') {
        address
    } else {
        format!("{address}:{ADB_WIFI_PORT}")
    };
    shared.update_status(|s| {
        s.connect_note = Some((true, format!("正在连接 {address}…")));
    });
    thread::spawn(move || connect_blocking(&shared, &adb, &address, None));
}

/// Connects to a phone discovered over mDNS. Android 11+ wireless debugging
/// uses a TLS port; some adb builds only enable TLS when addressed by the
/// mDNS service name rather than by `ip:port`, so try both.
pub fn connect_mdns(shared: Arc<Shared>, svc: MdnsService) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    let address = svc.address.clone();
    shared.update_status(|s| {
        s.connect_note = Some((true, format!("正在连接 {address}…")));
    });
    thread::spawn(move || connect_blocking(&shared, &adb, &address, Some(&svc)));
}

fn connect_blocking(shared: &Shared, adb: &PathBuf, address: &str, svc: Option<&MdnsService>) {
    let note = match adb_connect(adb, svc, address) {
        // adb prints "failed to connect" with exit status 0 on older versions.
        Ok(out) if out.contains("connected to") => {
            log::info!("phone connected over WiFi at {address}");
            remember_address(shared, address);
            (true, format!("已连接 {address}，请在上方手机列表点「镜像」开始投屏"))
        }
        Ok(out) | Err(out) => {
            log::warn!("cannot connect to {address}: {out}");
            (false, format!("连接 {address} 失败：{}", connect_error_hint(&out)))
        }
    };
    shared.update_status(|s| s.connect_note = Some(note));
}

/// `adb connect` to a wireless-debugging TLS port sometimes works only via the
/// mDNS service name (`adb-SERIAL-xxxx`), not via raw `ip:port`.
fn adb_connect(adb: &PathBuf, svc: Option<&MdnsService>, address: &str) -> Result<String, String> {
    let first = adb::run(adb, &["connect", address]);
    if matches!(&first, Ok(out) if out.contains("connected to")) {
        return first;
    }
    if let Some(svc) = svc {
        let by_name = adb::run(adb, &["connect", &svc.name]);
        if matches!(&by_name, Ok(out) if out.contains("connected to")) {
            return by_name;
        }
    }
    first
}

/// True if adb already lists this mDNS service, whether under `ip:port` or
/// under its service name.
fn is_service_connected(connected: &HashSet<String>, svc: &MdnsService) -> bool {
    connected.contains(&svc.address) || connected.iter().any(|s| s.starts_with(&svc.name))
}

/// Turning a raw adb error into something actionable: a discovered mDNS port
/// is useless until the phone has been paired (or until the port is refreshed).
fn connect_error_hint(err: &str) -> String {
    let lower = err.to_ascii_lowercase();
    if lower.contains("unauthorized")
        || lower.contains("authenticate")
        || lower.contains("pair")
        || lower.contains("key")
    {
        format!(
            "{}（请先在手机「无线调试 → 使用配对码配对设备」配对一次，或插数据线点「使用 WiFi」）",
            err.trim()
        )
    } else if lower.contains("refused")
        || lower.contains("10061")
        || lower.contains("timeout")
        || lower.contains("timed out")
    {
        format!("{}（端口可能已过期，在手机上重新开关无线调试后再试）", err.trim())
    } else if lower.contains("failed to connect to") {
        format!(
            "{}（mDNS 已发现端口但 adb 未连上：确认手机已配对，或插一次数据线点「使用 WiFi」改用固定端口）",
            err.trim()
        )
    } else {
        err.trim().to_string()
    }
}

pub fn disconnect(shared: Arc<Shared>, address: String, forget: bool) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    stop(&address);
    thread::spawn(move || {
        let _ = adb::run(&adb, &["disconnect", &address]);
        if forget {
            let mut s = shared.settings.lock().unwrap();
            s.wifi_phones.retain(|p| p != &address);
            s.save();
        }
        shared.changed();
    });
}

/// Puts adbd back into USB-only mode, closing its network port, and
/// forgets the phone's WiFi address.
pub fn disable_wifi(shared: Arc<Shared>, device: AdbDevice) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    stop(&device.serial);
    thread::spawn(move || {
        match adb::run(&adb, &["-s", &device.serial, "usb"]) {
            Ok(_) => log::info!("{}: WiFi debugging turned off", device.model),
            Err(e) => log::warn!("{}: cannot turn off WiFi debugging: {e}", device.model),
        }
        if device.wifi {
            let _ = adb::run(&adb, &["disconnect", &device.serial]);
            let mut s = shared.settings.lock().unwrap();
            s.wifi_phones.retain(|p| p != &device.serial);
            s.save();
        }
        shared.changed();
    });
}

/// Watches mDNS for wireless-debugging ports (Android 11+ rotates the port
/// every time the switch is toggled) and reconnects remembered phones
/// automatically. Starts alongside `detect` and `reconnect_saved`.
pub fn spawn_mdns(shared: Arc<Shared>) {
    thread::Builder::new()
        .name("mirror-mdns".into())
        .spawn(move || loop {
            thread::sleep(Duration::from_secs(2));
            let Some(adb) = shared.status().adb_path.clone() else {
                continue;
            };
            if !shared.settings().mirror.mdns_auto {
                shared.update_status(|s| {
                    if !s.mdns_services.is_empty() || s.mdns_pairing.is_some() || s.mdns_note.is_some() {
                        s.mdns_services.clear();
                        s.mdns_pairing = None;
                        s.mdns_note = None;
                    }
                });
                continue;
            }
            discover_once(shared.clone(), &adb);
        })
        .expect("spawn mirror-mdns thread");
}

/// One discovery pass: publish what mDNS sees, and bring back any remembered
/// phone whose port just changed.
fn discover_once(shared: Arc<Shared>, adb: &PathBuf) {
    let (all, note) = match adb::mdns_services(adb) {
        Ok(list) => (list, None),
        Err(e) => (Vec::new(), Some(mdns_hint(&e))),
    };
    let pairing = all.iter().find(|s| s.kind == MdnsKind::Pairing).cloned();
    let services: Vec<MdnsService> = all
        .into_iter()
        .filter(|s| s.kind == MdnsKind::Connect)
        .collect();
    let connected = adb::device_serials(adb);
    let remembered = shared.settings().wifi_phones.clone();
    let known_serials: Vec<String> = shared
        .status()
        .usb_devices
        .iter()
        .filter(|d| !d.wifi && d.wifi_debugging)
        .map(|d| d.serial.clone())
        .collect();

    let mut changed = false;
    for svc in &services {
        if is_service_connected(&connected, svc) {
            continue;
        }
        // Only auto-connect phones we already know, so a neighbour's phone
        // advertising on the same Wi-Fi is never connected behind the user's back.
        if !known_phone(svc, &remembered, &known_serials) {
            continue;
        }
        if !matches!(adb_connect(adb, Some(svc), &svc.address), Ok(out) if out.contains("connected to")) {
            log::debug!("mDNS phone at {} is not connectable yet", svc.address);
            continue;
        }
        log::info!("mDNS found wireless debugging at {}, reconnecting", svc.address);
        let old_serial = remember_address(&shared, &svc.address);
        changed = true;
        // If this phone's mirror window was open on the old port, move it to
        // the new one so the session survives a phone reboot / toggle.
        if let Some(old) = old_serial {
            if shared.status().mirroring.contains(&old) {
                stop(&old);
                start(
                    shared.clone(),
                    AdbDevice {
                        serial: svc.address.clone(),
                        model: phone_model(&svc.name),
                        wifi: true,
                        wifi_debugging: true,
                    },
                );
            }
        }
    }
    if changed
        || shared.status().mdns_services != services
        || shared.status().mdns_pairing != pairing
        || shared.status().mdns_note != note
    {
        shared.update_status(|s| {
            s.mdns_services = services;
            s.mdns_pairing = pairing;
            s.mdns_note = note;
        });
    }
}

/// Pairs this PC with the phone once, using the port advertised while the
/// phone's "Pair device with pairing code" dialog is open.
pub fn pair(shared: Arc<Shared>, address: String, code: String) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    let code = code.trim().to_string();
    if code.len() < 6 {
        shared.update_status(|s| {
            s.pair_note = Some((false, "请输入手机屏幕上显示的 6 位配对码".into()));
        });
        return;
    }
    shared.update_status(|s| s.pair_note = Some((true, format!("正在配对 {address}…"))));
    thread::spawn(move || {
        let note = match adb::pair(&adb, &address, &code) {
            Ok(out) if out.to_ascii_lowercase().contains("successfully paired") => {
                log::info!("paired with wireless debugging at {address}");
                (true, "配对成功！现在可以点「连接」并自动重连了".to_string())
            }
            Ok(out) | Err(out) => {
                log::warn!("cannot pair with {address}: {out}");
                (false, format!("配对失败：{}", out.trim()))
            }
        };
        shared.update_status(|s| s.pair_note = Some(note));
    });
}

/// True if this mDNS service is a phone we have seen before, matched by host
/// IP (the port is what moves) or by the serial inside the service name.
fn known_phone(svc: &MdnsService, remembered: &[String], known_serials: &[String]) -> bool {
    let Some((host, _)) = svc.address.rsplit_once(':') else {
        return false;
    };
    if remembered.iter().any(|a| host_of(a) == Some(host)) {
        return true;
    }
    let Some(name_serial) = svc.name.strip_prefix("adb-").and_then(|n| n.rsplit_once('-')) else {
        return false;
    };
    known_serials
        .iter()
        .any(|s| s == name_serial.0 || s.starts_with(name_serial.0))
}

fn host_of(address: &str) -> Option<&str> {
    address.rsplit_once(':').map(|(h, _)| h)
}

/// Replaces the remembered `ip:oldport` for this phone with `ip:newport`,
/// returning the old address if it changed.
fn remember_address(shared: &Shared, address: &str) -> Option<String> {
    let host = host_of(address)?;
    let mut s = shared.settings.lock().unwrap();
    let mut old = None;
    for a in &mut s.wifi_phones {
        if host_of(a) == Some(host) && a != address {
            old = Some(a.clone());
            *a = address.to_string();
            break;
        }
    }
    if !s.wifi_phones.iter().any(|a| a == address) {
        s.wifi_phones.push(address.to_string());
    }
    s.save();
    old
}

/// `adb-R5CT1234ABC-xYz12a` -> `R5CT1234ABC`.
pub fn phone_model(name: &str) -> String {
    name.strip_prefix("adb-")
        .and_then(|n| n.rsplit_once('-'))
        .map(|(s, _)| s.to_string())
        .unwrap_or_else(|| "WiFi 手机".to_string())
}

fn mdns_hint(err: &str) -> String {
    if cfg!(windows) && (err.contains("mdns") || err.contains("Bonjour") || err.contains("available")) {
        "mDNS 不可用：请放行 UDP 5353，或设置 ADB_MDNS_OPENSCREEN=1 后重启 adb"
            .to_string()
    } else {
        format!("mDNS 发现失败：{err}")
    }
}

/// Re-connects remembered WiFi phones at startup.
pub fn reconnect_saved(shared: Arc<Shared>) {
    let phones = shared.settings().wifi_phones;
    if phones.is_empty() {
        return;
    }
    thread::spawn(move || {
        // Wait for the adb thread to find adb.
        thread::sleep(Duration::from_secs(2));
        let Some(adb) = shared.status().adb_path.clone() else {
            return;
        };
        for address in phones {
            if connects(&adb, &address) {
                continue;
            }
            // The port is the part that moves between sessions: a fresh
            // `adb tcpip` or a new wireless-debugging session picks another
            // one. Retry the same host on adb's default port before giving up.
            if let Some((host, _)) = address.rsplit_once(':') {
                let fallback = format!("{host}:{ADB_WIFI_PORT}");
                if fallback != address {
                    let _ = adb::run(&adb, &["connect", &fallback]);
                }
            }
        }
        shared.changed();
    });
}

/// `adb connect` reports success by printing "connected to …"; older
/// versions exit 0 even when they print "failed to connect".
fn connects(adb: &PathBuf, address: &str) -> bool {
    matches!(adb::run(adb, &["connect", address]), Ok(out) if out.contains("connected to"))
}

/// A button in the PC-side navigation bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhoneAction {
    Back,
    Home,
    Recents,
    VolumeUp,
    VolumeDown,
    Power,
    Notifications,
    Screenshot,
}

impl PhoneAction {
    fn shell_command(self) -> &'static str {
        match self {
            PhoneAction::Back => "input keyevent 4",
            PhoneAction::Home => "input keyevent 3",
            PhoneAction::Recents => "input keyevent 187",
            PhoneAction::VolumeUp => "input keyevent 24",
            PhoneAction::VolumeDown => "input keyevent 25",
            PhoneAction::Power => "input keyevent 26",
            PhoneAction::Notifications => "cmd statusbar expand-notifications",
            PhoneAction::Screenshot => "",
        }
    }
}

/// One long-lived `adb shell` per phone, so buttons don't wait for adb to
/// start every time.
fn shells() -> &'static Mutex<HashMap<String, Child>> {
    static SHELLS: OnceLock<Mutex<HashMap<String, Child>>> = OnceLock::new();
    SHELLS.get_or_init(Default::default)
}

/// Presses a phone button (Back, Home...) without touching the phone.
pub fn phone_action(shared: Arc<Shared>, serial: String, action: PhoneAction) {
    let Some(adb) = shared.status().adb_path.clone() else {
        return;
    };
    if action == PhoneAction::Screenshot {
        thread::spawn(move || screenshot(&shared, &adb, &serial));
        return;
    }
    thread::spawn(move || {
        use std::io::Write;
        let line = format!("{}\n", action.shell_command());
        let mut map = shells().lock().unwrap();
        for attempt in 0..2 {
            let alive = map
                .get_mut(&serial)
                .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
            if !alive || attempt == 1 {
                let child = adb::command(&adb)
                    .args(["-s", &serial, "shell"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn();
                match child {
                    Ok(c) => {
                        if let Some(mut old) = map.insert(serial.clone(), c) {
                            let _ = old.kill();
                            let _ = old.wait();
                        }
                    }
                    Err(e) => {
                        log::warn!("cannot reach the phone: {e}");
                        return;
                    }
                }
            }
            let sent = map
                .get_mut(&serial)
                .and_then(|c| c.stdin.as_mut())
                .map(|stdin| stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()));
            if matches!(sent, Some(Ok(()))) {
                return;
            }
        }
        log::warn!("phone button failed");
    });
}

/// Saves the phone's screen to Downloads/Extendo/Screenshots.
fn screenshot(shared: &Shared, adb: &PathBuf, serial: &str) {
    let dir = shared.settings().save_dir.join("Screenshots");
    let _ = std::fs::create_dir_all(&dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = dir.join(format!("Phone {stamp}.png"));
    let out = adb::command(adb)
        .args(["-s", serial, "exec-out", "screencap", "-p"])
        .output();
    match out {
        Ok(o) if o.status.success() && o.stdout.starts_with(b"\x89PNG") => {
            if std::fs::write(&path, &o.stdout).is_ok() {
                log::info!("screenshot saved to {}", path.display());
            }
        }
        _ => log::warn!("couldn't take a screenshot of the phone"),
    }
}

/// Keyboard shortcuts in the mirror window, shown in the PC app.
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("Alt+O", "关闭手机屏幕（镜像继续运行）"),
    ("Alt+Shift+O", "重新打开手机屏幕"),
    ("Alt+P", "电源键（锁屏 / 唤醒）"),
    ("Alt+H  ·  中键", "主页"),
    ("Alt+B  ·  右键", "返回"),
    ("Alt+S", "最近任务"),
    ("Alt+M", "菜单"),
    ("Alt+↑ / Alt+↓", "音量加 / 减"),
    ("Alt+N", "打开通知"),
    ("Alt+Shift+N", "关闭通知"),
    ("Alt+R", "旋转手机屏幕"),
    ("Alt+← / Alt+→", "只旋转镜像窗口"),
    ("Alt+Z / Alt+Shift+Z", "冻结 / 恢复画面"),
    ("Ctrl+拖拽", "双指缩放与旋转"),
    ("右键（已关闭屏幕）", "唤醒手机"),
    ("Alt+F", "全屏"),
    ("Alt+G", "像素级 1:1 大小"),
    ("Alt+W", "适应窗口，去除黑边"),
    ("Alt+C / Alt+X", "在手机上复制 / 剪切"),
    ("Alt+V", "将 PC 剪贴板粘贴到手机"),
    ("Alt+Shift+V", "将 PC 剪贴板作为文本输入"),
    ("Alt+I", "在终端显示帧率"),
    (
        "将 .apk 拖到窗口上",
        "在手机上安装该应用",
    ),
    (
        "将任意文件拖到窗口上",
        "复制到手机的 Download 文件夹",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_error_hints_pairing_and_stale_port() {
        let auth = connect_error_hint("failed to authenticate");
        assert!(auth.contains("配对"), "{auth}");
        let refused = connect_error_hint("failed to connect: Connection refused");
        assert!(refused.contains("端口"), "{refused}");
        let bare = connect_error_hint("failed to connect to 192.168.66.139:43823");
        assert!(bare.contains("配对"), "{bare}");
        assert_eq!(connect_error_hint("  unknown error \n"), "unknown error");
    }

    #[test]
    fn mdns_service_connected_under_either_serial() {
        let svc = MdnsService {
            name: "adb-FQZ5RPJCXMQJ8999-abc123".into(),
            address: "192.168.66.139:43823".into(),
            kind: MdnsKind::Connect,
        };
        let by_ip = HashSet::from(["192.168.66.139:43823".to_string()]);
        let by_name = HashSet::from(["adb-FQZ5RPJCXMQJ8999-abc123._adb-tls-connect._tcp".to_string()]);
        assert!(is_service_connected(&by_ip, &svc));
        assert!(is_service_connected(&by_name, &svc));
        assert!(!is_service_connected(&HashSet::new(), &svc));
    }
}
