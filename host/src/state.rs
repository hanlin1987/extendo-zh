//! State shared between the server threads and the GUI.

use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::backend::Mode;
use crate::protocol;

/// 面板里可拖拽的三种视频编码。
///
/// 名字写成固定的小写字符串存进 settings.json，以后加编码也不会让老配置
/// 读不出来。窗口和串流线程都只用这个跨平台类型；真正映射到 NVENC GUID
/// 的动作留给 Windows 下的 hw_encoder::Codec。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecPref {
    H264,
    Hevc,
    Av1,
}

impl CodecPref {
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];

    /// 面板上显示的短名字。用 H.265 作为 HEVC 的别名，和日志保持一致。
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "H.265 (HEVC)",
            Self::Av1 => "AV1",
        }
    }
}

/// User settings, saved to the config directory as JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub port: u16,
    pub mode: Mode,
    /// Linux connector name or Windows monitor index; `None` = automatic.
    pub monitor: Option<String>,
    /// Defaults used when the device leaves quality on "Auto".
    pub fps: u32,
    pub bitrate_mbps: u32,
    /// Divides the device resolution to make things bigger.
    pub scale: f32,
    pub usb: bool,
    pub wifi: bool,
    pub clipboard: bool,
    pub save_dir: PathBuf,
    pub dark_theme: bool,
    pub mirror: MirrorSettings,
    /// Phones added for WiFi mirroring (ip:port).
    pub wifi_phones: Vec<String>,
    /// Last address typed for phone storage over WiFi.
    pub storage_address: String,
    /// Tablets allowed to connect over WiFi without asking.
    pub trusted_devices: Vec<TrustedDevice>,
    /// Windows: Extendo switches Virtual Display Driver's monitor on only
    /// while a tablet is connected.
    pub manage_virtual_display: bool,
    /// 客户端连上时按顺序自动启动的文件/程序（v0.7.0）。已在运行的 exe
    /// 不会重复启动；每个条目各自记住是否静默。
    pub autostart: Vec<AutostartItem>,
    /// 最后一个客户端断开后，自动关闭由本功能拉起的程序（v0.7.0）。
    pub autostart_close: bool,
    /// 断开后延迟多少分钟再关闭，0 = 立即（v0.7.0）。
    pub autostart_close_min: f32,
    /// 设置文件的版本号，0 / 缺省 = 0.3.37 及更早写的文件。
    ///
    /// 存在的理由只有一个：v0.3.38 起剪贴板同步改为**默认关闭**，而老配置
    /// 文件里那个 `clipboard: true` 不是用户勾的，是旧默认值写下去的。没有
    /// 这个标记就无法区分"用户主动开着"和"从没碰过"，只能一律尊重文件，
    /// 结果就是默认值改了、用户看到的还是开着。
    #[serde(default)]
    pub settings_version: u32,
    /// 用户拖拽出来的编码器优先顺序。最前面先尝试，驱动/客户端不支持时
    /// 自动往下退。只存名字，避免把 Windows 专用的 Codec 类型带进设置文件。
    #[serde(default)]
    pub codec_order: Vec<CodecPref>,
    /// Last tablet's screen size after scaling, for sizing the Windows
    /// virtual display when setting it up.
    pub tablet_size: Option<(u32, u32)>,
    /// Closing the window keeps Extendo running (tray icon).
    pub run_in_background: bool,
    /// Settings as on disk before command-line options changed them for
    /// this run; those options are never saved.
    #[serde(skip)]
    pub on_disk: Option<Box<Settings>>,
    /// Test-only: allow UDP video/input for loopback peers (emulators NAT
    /// the guest to 127.0.0.1). Never persisted.
    #[serde(skip)]
    pub udp_loopback: bool,
    /// Test-only: capture an animated test pattern instead of the screen.
    #[serde(skip)]
    pub test_capture: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub id: String,
    pub name: String,
}

/// 「客户端连上时自动启动」的一条配置（v0.7.0）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutostartItem {
    /// 文件或程序的完整路径。
    pub path: String,
    /// 静默启动：不弹控制台黑框（对 .exe 与 .bat/.cmd 生效）。
    pub silent: bool,
}

/// Options for Extendo Mirror (scrcpy).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MirrorSettings {
    /// Longest side in pixels; 0 = full resolution.
    pub max_size: u32,
    pub bitrate_mbps: u32,
    pub max_fps: u32,
    pub audio: bool,
    /// Phone screen off while mirroring keeps working.
    pub screen_off: bool,
    pub stay_awake: bool,
    pub show_touches: bool,
    pub always_on_top: bool,
    pub fullscreen: bool,
    /// Simulate a physical keyboard (better for games and layouts).
    pub physical_keyboard: bool,
    pub power_off_on_close: bool,
    pub record: bool,
    pub camera: bool,
    /// Back / Home / Recents bar drawn under the phone in the mirror window.
    pub navbar: bool,
    /// Discover wireless-debugging ports over mDNS and reconnect remembered
    /// phones automatically when Android rotates the port.
    pub mdns_auto: bool,
}

impl Default for MirrorSettings {
    fn default() -> Self {
        Self {
            max_size: 0,
            bitrate_mbps: 8,
            max_fps: 60,
            audio: true,
            screen_off: false,
            stay_awake: true,
            show_touches: false,
            always_on_top: false,
            fullscreen: false,
            physical_keyboard: false,
            power_off_on_close: false,
            record: false,
            camera: false,
            navbar: true,
            mdns_auto: true,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            port: protocol::DEFAULT_PORT,
            mode: Mode::Extend,
            monitor: None,
            fps: 60,
            // 上限语义，0 = 不限制（v0.3.40）。默认不干预：客户端自己知道屏幕
            // 多大、链路多快，主机只在用户主动设了一个数时才往下截。
            bitrate_mbps: 0,
            scale: 1.0,
            usb: true,
            wifi: true,
            // 剪贴板同步默认关闭（v0.3.38）。桌面剪贴板里什么都有 —— 密码
            // 管理器的临时口令、剪贴的验证码、刚复制的一段私聊 —— 而串流
            // 一旦连上就是长期在线。同步属于"用户明确要才开"的功能，不该
            // 在用户不知情的时候把主机剪贴板推给客户端。
            clipboard: false,
            save_dir: default_save_dir(),
            dark_theme: true,
            mirror: MirrorSettings::default(),
            wifi_phones: Vec::new(),
            storage_address: String::new(),
            trusted_devices: Vec::new(),
            manage_virtual_display: true,
            autostart: Vec::new(),
            autostart_close: true,
            autostart_close_min: 1.0,
            // 实测 H.264 的端到端延迟最低，所以新装用户的默认顺序是它优先。
            // 老配置文件缺这个字段时会在 load() 里补成同样的顺序。
            codec_order: CodecPref::ALL.to_vec(),
            tablet_size: None,
            run_in_background: true,
            // 0 = 还没迁移过；load() 会把它推到 1，见那个字段的注释。
            settings_version: 0,
            on_disk: None,
            udp_loopback: false,
            test_capture: false,
        }
    }
}

fn default_save_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Extendo")
}

fn settings_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("extendo").join("settings.json"))
}

impl Settings {
    pub fn load() -> Self {
        let mut s: Settings = settings_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        // 一次性迁移：v0.3.38 把剪贴板同步改成默认关闭。0.3.37 及更早写下的
        // 文件里几乎都有一个 `clipboard: true`，那是旧默认值，不是用户勾的。
        // 迁移在内存里完成、不立刻写盘 —— 用户之后任何时候改设置都会连同
        // settings_version 一起保存，从此不再被这里覆盖。
        if s.settings_version < 1 {
            s.clipboard = false;
            s.settings_version = 1;
        }
        // v0.3.40：码率从"默认值"改成"上限"。旧的 12 是默认值语义下留下的
        // 数字，在新语义里会变成一道硬顶（客户端想要 30 Mbit/s 也只给 12），
        // 正好复现"怎么调都糊"。旧值从来没在会话里生效过，所以它不是用户
        // 真实表达的"上限"——迁移成 0（不限制），把决定权还给客户端。
        if s.settings_version < 2 {
            s.bitrate_mbps = 0;
            s.settings_version = 2;
        }
        // 老配置没有 codec_order，Serde 会给一个空 Vec；空/重复/漏项都视为
        // "用户没排过"，补成默认顺序。用户真正拖过、三种都齐全的顺序不改。
        let complete = s.codec_order.len() == CodecPref::ALL.len()
            && CodecPref::ALL.iter().all(|c| s.codec_order.contains(c));
        if !complete {
            s.codec_order = CodecPref::ALL.to_vec();
        }
        // 上限被设成 0 时 fps 只作为"客户端选自动"的默认值，不再限制。
        s
    }

    pub fn save(&self) {
        let Some(path) = settings_path() else { return };
        // Keep the saved values of anything overridden on the command line.
        let mut out = self.clone();
        if let Some(base) = &self.on_disk {
            out.port = base.port;
            out.mode = base.mode;
            out.monitor = base.monitor.clone();
            out.fps = base.fps;
            out.bitrate_mbps = base.bitrate_mbps;
            out.scale = base.scale;
            out.usb = base.usb;
            out.wifi = base.wifi;
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(&out) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    log::warn!("cannot save settings to {}: {e}", path.display());
                }
            }
            Err(e) => log::warn!("cannot encode settings: {e}"),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Viewer {
    /// Session id, so the GUI can address「断开」at one viewer (v0.6.0).
    pub id: u64,
    pub name: String,
    pub address: String,
    pub usb: bool,
    /// Monitor this session shows, and the name the host gives it.
    pub screen: u8,
    pub screen_name: String,
    /// The monitor this session shows is the desktop's primary one.
    pub primary: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub mbps: f32,
    pub encode_ms: f32,
    /// Streaming with a hardware (GPU) encoder.
    pub hw: bool,
    /// Why hardware encode is unavailable, when it is.
    pub hw_note: String,
    /// Actual codec this stream carries: "H264" / "H265" / "AV1". Set when the
    /// encoder is actually running; the empty default lets the GUI hide the
    /// line until it has a real value.
    pub codec: String,
    /// Human-readable encoder name: the hardware MFT's friendly name or
    /// "openh264" for the software fallback. Matches what encoder_name()
    /// returns at the moment the Viewer status is published.
    pub encoder_name: String,
    /// This session may inject the keyboard. Only one may: the desktop has a
    /// single keyboard focus, so a second sender types into whatever window
    /// it happens to be on. Given to the primary screen's viewer, or to the
    /// only remaining one.
    pub has_keyboard: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferState {
    Running,
    Done,
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct Transfer {
    pub id: u32,
    pub name: String,
    /// true = device to PC.
    pub incoming: bool,
    pub size: u64,
    pub done: u64,
    pub state: TransferState,
    /// Where an incoming file was saved.
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdbDevice {
    pub serial: String,
    pub model: String,
    pub wifi: bool,
    /// adb is listening on the network (port 5555), even if on USB now.
    pub wifi_debugging: bool,
}

/// A wireless-debugging service advertised over mDNS (Android 11+).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MdnsKind {
    /// `_adb-tls-connect._tcp`: pass to `adb connect`.
    Connect,
    /// `_adb-tls-pairing._tcp`: pass to `adb pair`, only while the pairing dialog is open.
    Pairing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdnsService {
    /// Instance name such as `adb-R5CT1234ABC-xYz12a`; carries the serial.
    pub name: String,
    /// Current `ip:port` to pass to `adb connect` / `adb pair`.
    pub address: String,
    pub kind: MdnsKind,
}

/// A phone running the Extendo storage server, found on WiFi.
#[derive(Debug, Clone, PartialEq)]
pub struct StoragePhone {
    pub name: String,
    pub address: String,
    pub port: u16,
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    /// Error from binding the port, if any.
    pub server_error: Option<String>,
    pub adb_path: Option<PathBuf>,
    /// All devices adb sees, USB and WiFi.
    pub usb_devices: Vec<AdbDevice>,
    /// scrcpy used by Extendo Mirror, with its version line.
    pub scrcpy: Option<(PathBuf, String)>,
    /// Serials with a mirror window open.
    pub mirroring: Vec<String>,
    /// Busy message per serial (e.g. "Switching to WiFi…").
    pub mirror_busy: Vec<(String, String)>,
    /// Wireless-debugging connect ports currently advertised over mDNS.
    pub mdns_services: Vec<MdnsService>,
    /// Pairing port advertised while the phone's pairing dialog is open.
    pub mdns_pairing: Option<MdnsService>,
    /// Why mDNS discovery isn't working, if known (shown in the mirror card).
    pub mdns_note: Option<String>,
    /// Result of a one-time wireless debugging pairing attempt.
    pub pair_note: Option<(bool, String)>,
    /// Result of the last manual WiFi connect attempt: (ok, message).
    /// Without this, a failed `adb connect` is silent in the UI.
    pub connect_note: Option<(bool, String)>,
    pub storage_phones: Vec<StoragePhone>,
    pub storage_searching: bool,
    /// A tablet waiting for the user to allow it.
    pub pairing: Option<PairingRequest>,
    /// Code shown while pairing; the tablet shows the same one.
    pub pairing_code: String,
    /// One entry per connected viewer. v0.6.0 lets the host serve up to two
    /// screens at once, so this is a list rather than a single slot.
    pub viewers: Vec<Viewer>,
    pub transfers: Vec<Transfer>,
}

impl Status {
    /// The viewer the single-viewer UI talks about, and the one a command with
    /// no explicit target goes to.
    pub fn viewer(&self) -> Option<&Viewer> {
        self.viewers.first()
    }
}

#[derive(Debug, Clone)]
pub struct PairingRequest {
    pub id: String,
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingDecision {
    Deny,
    AllowOnce,
    AlwaysAllow,
}

/// Commands from the GUI to the connected viewer's session.
pub enum SessionCommand {
    SendFiles(Vec<PathBuf>),
    /// Drop the session and let the viewer reconnect on its own: that is what
    /// 「重新连接」 means — apply the settings that only take effect on a new
    /// handshake (resolution, fps, encoder).
    Disconnect,
    /// 「断开连接」: say goodbye ([`crate::protocol::MSG_BYE`]) and only then
    /// close. The viewer sees the BYE and stops auto-reconnecting, so the
    /// session really ends instead of coming straight back (v0.3.37).
    Kick,
    /// A new viewer took over. Same graceful close as `Kick`, but the viewer
    /// shows the neutral「连接已切换到新设备」message (v0.6.5).
    Takeover,
}

/// Where the UDP input thread forwards datagrams: the active session's
/// input sink, filtered by the viewer's address.
pub struct UdpInput {
    pub sink: Arc<Mutex<Box<dyn crate::backend::InputSink>>>,
    pub peer: std::net::IpAddr,
    /// The session that installed this sink. A kicked session must not clear
    /// the replacement session's input when it finally exits.
    pub session: u64,
}

#[derive(Default)]
pub struct Shared {
    pub settings: Mutex<Settings>,
    pub status: Mutex<Status>,
    pub log: Mutex<VecDeque<String>>,
    /// Session id -> command channel. One entry per connected viewer; v0.6.0
    /// serves up to two at once, each on its own monitor.
    pub sessions: Mutex<HashMap<u64, Sender<SessionCommand>>>,
    /// 每个已接受连接的 socket 克隆。新会话接管时可强制关掉卡死、无法
    /// 处理命令的旧连接；正常旧会话优先走 MSG_BYE，避免客户端自动重连。
    pub session_streams: Mutex<HashMap<u64, TcpStream>>,
    /// Monitor index -> the session showing it. A monitor has one viewer: a
    /// second one asking for it is refused instead of fighting over the
    /// duplicator.
    screens_taken: Mutex<HashMap<u8, u64>>,
    /// Answer channel for the pairing request in `Status::pairing`.
    pub pairing_reply: Mutex<Option<Sender<PairingDecision>>>,
    /// Set when a window can show pairing requests.
    pub has_gui: std::sync::atomic::AtomicBool,
    /// Low-latency input target while a session is active.
    pub udp_input: Mutex<Option<UdpInput>>,
    /// Session id allowed to inject the keyboard; `None` when nobody is.
    /// Kept here rather than per session because the answer changes when a
    /// viewer leaves, and the reader thread has to see the new answer.
    pub keyboard_owner: Mutex<Option<u64>>,
    /// Last video-probe datagram (address + when it arrived). The session
    /// learns its UDP video return address from real traffic instead of the
    /// TCP peer IP, which NATs (emulators, symmetric NAT) can rewrite.
    pub udp_video_probe: Mutex<Option<(std::net::SocketAddr, std::time::Instant)>>,
    /// Every live session's input sink (weak: a session unregisters itself by
    /// going away). Kept so that quitting the app can let go of a key the
    /// viewer was still holding - session threads are detached, so the process
    /// takes them down without running their teardown (v0.8.7).
    pub input_sinks: Mutex<Vec<std::sync::Weak<Mutex<Box<dyn crate::backend::InputSink>>>>>,
    /// Each live session's "keep capturing" switch. Taking a screen over clears
    /// the loser's switch first, so its capture lets go of the monitor at once
    /// instead of the winner waiting for the old thread to finish what it was
    /// doing - which is tens of seconds when that is encoder setup, because
    /// `DuplicateOutput` only allows one duplication per monitor (v0.8.8).
    pub session_capture: Mutex<Vec<(u64, std::sync::Arc<std::sync::atomic::AtomicBool>)>>,
    repaint: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Shared {
    pub fn new(settings: Settings) -> Arc<Self> {
        Arc::new(Self {
            settings: Mutex::new(settings),
            ..Default::default()
        })
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Remember a session's input sink so quitting can release its keys.
    pub fn register_input(&self, sink: &Arc<Mutex<Box<dyn crate::backend::InputSink>>>) {
        let mut sinks = self.input_sinks.lock().unwrap();
        // Sessions that are gone can't hold a key: drop their entries first so
        // the list stays as long as the number of live sessions, not the
        // number of connections since the app started.
        sinks.retain(|w| w.strong_count() > 0);
        sinks.push(Arc::downgrade(sink));
    }

    /// Let go of everything the viewers were holding, before the process dies.
    ///
    /// Session threads are detached and killed with the process, so their own
    /// teardown never runs on quit; a key held at that moment would stay down
    /// on the host desktop until a reboot (v0.8.7).
    pub fn release_all_input(&self) {
        let sinks: Vec<_> = self
            .input_sinks
            .lock()
            .unwrap()
            .iter()
            .filter_map(|w| w.upgrade())
            .collect();
        for sink in sinks {
            // A session that panicked while injecting poisons its lock; the
            // release still has to happen, so take the guard back anyway.
            sink.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .release_all();
        }
    }

    /// Registers a session's capture switch, before capture even starts: a
    /// viewer that is turned away while still waiting for the monitor (the
    /// takeover case) has to be stoppable too, or it grabs the screen the
    /// moment the previous session lets go.
    pub fn register_capture(&self, session: u64, running: &std::sync::Arc<std::sync::atomic::AtomicBool>) {
        let mut all = self.session_capture.lock().unwrap();
        all.retain(|(id, _)| *id != session);
        all.push((session, running.clone()));
    }

    pub fn forget_capture(&self, session: u64) {
        self.session_capture.lock().unwrap().retain(|(id, _)| *id != session);
    }

    /// Stops a session's capture: the thread drops the duplication (and with it
    /// the screen) within one wait slice.
    pub fn halt_capture(&self, session: u64) {
        for (id, running) in self.session_capture.lock().unwrap().iter() {
            if *id == session {
                running.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    pub fn status(&self) -> MutexGuard<'_, Status> {
        self.status.lock().unwrap()
    }

    /// Lets the GUI redraw when background threads change state.
    pub fn set_repaint(&self, f: impl Fn() + Send + 'static) {
        *self.repaint.lock().unwrap() = Some(Box::new(f));
    }

    pub fn changed(&self) {
        if let Some(f) = self.repaint.lock().unwrap().as_ref() {
            f();
        }
    }

    pub fn update_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status());
        self.changed();
    }

    pub fn update_transfer(&self, id: u32, incoming: bool, f: impl FnOnce(&mut Transfer)) {
        self.update_status(|s| {
            if let Some(t) = s
                .transfers
                .iter_mut()
                .find(|t| t.id == id && t.incoming == incoming)
            {
                f(t);
            }
        });
    }

    /// Sends a command to the connected viewer. Returns false if none.
    pub fn command(&self, cmd: SessionCommand) -> bool {
        self.command_to(None, cmd)
    }

    /// Sends to one session. `None` means "the first one", which is what the
    /// window's single-viewer buttons mean.
    pub fn command_to(&self, id: Option<u64>, cmd: SessionCommand) -> bool {
        let map = self.sessions.lock().unwrap();
        match id {
            Some(id) => map.get(&id).map(|tx| tx.send(cmd).is_ok()).unwrap_or(false),
            None => map.values().next().map(|tx| tx.send(cmd).is_ok()).unwrap_or(false),
        }
    }

    /// Claims a monitor for a session, evicting whoever had it.
    /// Caller is responsible for kicking the evicted session first.
    pub fn force_take_screen(&self, screen: u8, session: u64) {
        self.screens_taken
            .lock()
            .unwrap()
            .insert(screen, session);
    }

    pub fn screen_busy(&self, screen: u8) -> bool {
        self.screens_taken.lock().unwrap().contains_key(&screen)
    }

    /// The session currently showing `screen`, if any. Used to kick only the
    /// viewer on the screen a new client asked for, leaving viewers on other
    /// screens streaming.
    pub fn screen_owner(&self, screen: u8) -> Option<u64> {
        self.screens_taken.lock().unwrap().get(&screen).copied()
    }

    /// Gives back every monitor a session held. Called when it ends, so the
    /// next viewer can pick that screen up straight away.
    pub fn release_session_screens(&self, session: u64) {
        self.screens_taken
            .lock()
            .unwrap()
            .retain(|_, owner| *owner != session);
    }

    /// Answers the pending pairing request.
    pub fn answer_pairing(&self, decision: PairingDecision) {
        if let Some(tx) = self.pairing_reply.lock().unwrap().take() {
            let _ = tx.send(decision);
        }
        self.update_status(|s| s.pairing = None);
    }

    pub fn push_log(&self, line: String) {
        let mut log = self.log.lock().unwrap();
        if log.len() >= 300 {
            log.pop_front();
        }
        log.push_back(line);
        drop(log);
        self.changed();
    }
}

#[cfg(test)]
mod capture_switch_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// 接管别的会话时，先按掉它的采集开关；它就会在一个等待片内放开屏幕，
    /// 新会话不用干等一个可能正卡在编码器建立里的线程（v0.8.8）。
    #[test]
    fn taking_a_screen_over_stops_the_old_capture() {
        let shared = Shared::new(Settings::default());
        let old = Arc::new(AtomicBool::new(true));
        let new = Arc::new(AtomicBool::new(true));
        shared.register_capture(7, &old);
        shared.register_capture(8, &new);

        shared.halt_capture(7);
        assert!(!old.load(Ordering::Relaxed), "被顶掉的会话应当放开屏幕");
        assert!(new.load(Ordering::Relaxed), "别的会话不该被牵连");

        // 会话收尾后条目要消失，不然这张表会随着连接数一直长。
        shared.forget_capture(7);
        assert!(shared.session_capture.lock().unwrap().iter().all(|(id, _)| *id != 7));
    }

    /// 同一个会话重新登记（重连）只留一条，旧的开关不该继续被按。
    #[test]
    fn a_session_registers_its_switch_once() {
        let shared = Shared::new(Settings::default());
        let first = Arc::new(AtomicBool::new(true));
        let second = Arc::new(AtomicBool::new(true));
        shared.register_capture(3, &first);
        shared.register_capture(3, &second);

        assert_eq!(shared.session_capture.lock().unwrap().len(), 1);
        shared.halt_capture(3);
        assert!(!second.load(Ordering::Relaxed));
        assert!(first.load(Ordering::Relaxed), "旧开关不该再被碰");
    }
}
