//! USB mode: keeps `adb reverse tcp:PORT tcp:PORT` set up for every attached
//! device, so the app can reach the host at 127.0.0.1 over the USB cable.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::state::{AdbDevice, MdnsKind, MdnsService, Shared};

pub fn spawn(shared: Arc<Shared>, port: u16) {
    let Some(adb) = find_adb() else {
        log::warn!(
            "adb not found: USB mode disabled. Install Android platform-tools or set SMON_ADB=/path/to/adb"
        );
        return;
    };
    log::info!("USB mode: using {}", adb.display());
    shared.update_status(|s| s.adb_path = Some(adb.clone()));
    thread::Builder::new()
        .name("adb".into())
        .spawn(move || {
            let mut reversed: HashSet<String> = HashSet::new();
            // Per-serial `adb tcpip` state; re-read on the slow checks only.
            let mut tcp: HashMap<String, bool> = HashMap::new();
            let mut tick: u32 = 0;
            loop {
                tick = tick.wrapping_add(1);
                if !shared.settings().usb {
                    reversed.clear();
                    shared.update_status(|s| s.usb_devices.clear());
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
                // Every 10 s, re-check what rarely changes; only `adb devices`
                // runs on the other ticks.
                let slow = tick % 5 == 1;
                if slow {
                    tcp.clear();
                }
                let devices = list_devices(&adb, &mut tcp);
                {
                    let mut status = shared.status();
                    if status.usb_devices != devices {
                        status.usb_devices = devices.clone();
                        drop(status);
                        shared.changed();
                    }
                }
                let serials: Vec<String> = devices.into_iter().map(|d| d.serial).collect();
                reversed.retain(|s| serials.contains(s));
                tcp.retain(|s, _| serials.contains(s));
                // If the adb server restarted (another tool can do that), the
                // tunnels are gone: check and set them up again.
                let spec = format!("tcp:{port}");
                if slow {
                    reversed.retain(|s| {
                        run(&adb, &["-s", s, "reverse", "--list"])
                            .map(|list| list.contains(&spec))
                            .unwrap_or(false)
                    });
                }
                for serial in serials {
                    if reversed.contains(&serial) {
                        continue;
                    }
                    let ok = command(&adb)
                        .args(["-s", &serial, "reverse", &spec, &spec])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if ok {
                        log::info!("USB device {serial} ready (adb reverse {spec})");
                        reversed.insert(serial);
                    }
                }
                thread::sleep(Duration::from_secs(2));
            }
        })
        .expect("spawn adb thread");
}

/// Devices adb can talk to, over USB or WiFi (`adb connect`). `tcp` caches
/// the `adb tcpip` state per serial.
fn list_devices(adb: &PathBuf, tcp: &mut HashMap<String, bool>) -> Vec<AdbDevice> {
    let Ok(out) = command(adb).args(["devices", "-l"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut devices = Vec::new();
    for line in text.lines().skip(1) {
        let mut parts = line.split_whitespace();
        if let (Some(serial), Some(state)) = (parts.next(), parts.next()) {
            match state {
                "device" => {
                    let model = parts
                        .find_map(|p| p.strip_prefix("model:"))
                        .map(|m| m.replace('_', " "))
                        .unwrap_or_else(|| serial.to_string());
                    // `adb connect` devices are named ip:port; wireless
                    // debugging ones contain "_adb-tls-connect".
                    let wifi = serial.contains(':') || serial.contains("adb-tls");
                    let wifi_debugging = wifi
                        || *tcp
                            .entry(serial.to_string())
                            .or_insert_with(|| tcp_port_open(adb, serial));
                    devices.push(AdbDevice {
                        serial: serial.to_string(),
                        model,
                        wifi,
                        wifi_debugging,
                    });
                }
                "unauthorized" => {
                    log::warn!(
                        "USB device {serial}: accept the 'Allow USB debugging' prompt on the phone"
                    )
                }
                _ => {}
            }
        }
    }
    devices
}

/// True when `adb tcpip` left adbd listening on the network.
fn tcp_port_open(adb: &PathBuf, serial: &str) -> bool {
    run(
        adb,
        &["-s", serial, "shell", "getprop", "service.adb.tcp.port"],
    )
    .map(|p| p.trim().parse::<i32>().is_ok_and(|n| n > 0))
    .unwrap_or(false)
}

/// Serials currently connected to the adb server (USB or WiFi). Cheaper than
/// `list_devices`, which also probes `adb tcpip` state per device.
pub fn device_serials(adb: &PathBuf) -> HashSet<String> {
    let mut out = HashSet::new();
    let Ok(text) = run(adb, &["devices"]) else {
        return out;
    };
    for line in text.lines().skip(1) {
        let mut parts = line.split_whitespace();
        if let (Some(serial), Some("device")) = (parts.next(), parts.next()) {
            out.insert(serial.to_string());
        }
    }
    out
}

/// Wireless-debugging (`_adb-tls-connect._tcp`) services currently advertised
/// over mDNS. Android 11+ picks a fresh random port every time wireless
/// debugging is toggled, so this is how the host finds the current one.
pub fn mdns_services(adb: &PathBuf) -> Result<Vec<MdnsService>, String> {
    let out = run(adb, &["mdns", "services"])?;
    Ok(parse_mdns_services(&out))
}

/// Parses `adb mdns services` output. Typical lines:
///
/// ```text
/// List of discovered mdns services
/// adb-R5CT1234ABC-xYz12a	_adb-tls-connect._tcp	192.168.1.20:41237
/// adb-R5CT1234ABC-xYz12a	_adb-tls-pairing._tcp	192.168.1.20:41235
/// ```
///
/// Both connect and pairing services are reported; the pairing service only
/// appears while the phone's "Pair device with pairing code" dialog is open.
pub fn parse_mdns_services(text: &str) -> Vec<MdnsService> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?;
            let kind = parts.next()?;
            let address = parts.next()?;
            let kind = match kind.trim_end_matches('.') {
                "_adb-tls-connect._tcp" => MdnsKind::Connect,
                "_adb-tls-pairing._tcp" => MdnsKind::Pairing,
                _ => return None,
            };
            if !address.contains(':') || !name.starts_with("adb-") {
                return None;
            }
            let (host, port) = address.rsplit_once(':')?;
            if host.is_empty() || port.parse::<u16>().is_err() {
                return None;
            }
            Some(MdnsService {
                name: name.to_string(),
                address: address.to_string(),
                kind,
            })
        })
        .collect()
}

/// One-time pairing for Android 11+ wireless debugging (`adb pair ip:port CODE`).
pub fn pair(adb: &PathBuf, address: &str, code: &str) -> Result<String, String> {
    run(adb, &["pair", address, code])
}

/// Runs adb and returns stdout, or stderr as the error.
pub fn run(adb: &PathBuf, args: &[&str]) -> Result<String, String> {
    let out = command(adb)
        .args(args)
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { stdout } else { err })
    }
}

pub fn command(adb: &PathBuf) -> Command {
    let mut cmd = Command::new(adb);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn find_adb() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("SMON_ADB") {
        candidates.push(p.into());
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(dir) = me.parent() {
            candidates.push(dir.join(exe));
            candidates.push(dir.join("platform-tools").join(exe));
        }
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(sdk) = std::env::var_os(var) {
            candidates.push(PathBuf::from(sdk).join("platform-tools").join(exe));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local)
                .join("Android/Sdk/platform-tools")
                .join(exe),
        );
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|d| d.join(exe)));
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connect_and_pairing_services() {
        let out = "\
List of discovered mdns services
adb-R5CT1234ABC-xYz12a\t_adb-tls-connect._tcp\t192.168.1.20:41237
adb-R5CT1234ABC-xYz12a\t_adb-tls-pairing._tcp\t192.168.1.20:41235
adb-other-id-klmno\t_adb-tls-connect._tcp.\t192.168.1.21:39871
";
        let services = parse_mdns_services(out);
        assert_eq!(services.len(), 3);
        assert_eq!(services[0].name, "adb-R5CT1234ABC-xYz12a");
        assert_eq!(services[0].address, "192.168.1.20:41237");
        assert_eq!(services[0].kind, MdnsKind::Connect);
        assert_eq!(services[1].address, "192.168.1.20:41235");
        assert_eq!(services[1].kind, MdnsKind::Pairing);
        assert_eq!(services[2].address, "192.168.1.21:39871");
    }

    #[test]
    fn ignores_empty_and_malformed_output() {
        assert!(parse_mdns_services("List of discovered mdns services\n").is_empty());
        assert!(parse_mdns_services("adb-x\t_adb-tls-connect._tcp\t192.168.1.2:notaport").is_empty());
        assert!(parse_mdns_services("adb-x\t_adb-tls-connect._tcp\t").is_empty());
    }
}
