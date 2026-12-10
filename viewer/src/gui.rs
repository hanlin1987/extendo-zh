//! The viewer window: host discovery, pairing and the streamed picture.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use egui::{Color32, ColorImage, TextureHandle, TextureOptions};

// ---------------------------------------------------------------------------
// 主题：配色取自安卓客户端 Theme.kt（暗色方案 + 品牌蓝紫渐变），让两个端观感一致。
// ---------------------------------------------------------------------------
// 观看端的主色是紫色（v0.5.7 第二轮改成紫色；最早试过青绿，太跳）：主机的图标
// 是蓝紫，两端装在同一台机器上、托盘里并排出现时，光看颜色就能分出哪个是主机、
// 哪个是副屏。
const BRAND_BLUE: Color32 = Color32::from_rgb(0x7C, 0x3A, 0xED);
const BRAND_VIOLET: Color32 = Color32::from_rgb(0xC0, 0x6B, 0xF0);
/// Indigo：主按钮/选中色。
const ACCENT: Color32 = Color32::from_rgb(0x5A, 0x63, 0xFF);
// 底色与卡片色跟服务端（主机端）的深色调保持一致。
const BG: Color32 = Color32::from_rgb(0x0F, 0x11, 0x17);
const SURFACE_LOW: Color32 = Color32::from_rgb(0x1A, 0x1E, 0x2B);
const SURFACE: Color32 = Color32::from_rgb(0x20, 0x25, 0x35);
const SURFACE_HIGH: Color32 = Color32::from_rgb(0x26, 0x2C, 0x3D);
const OUTLINE: Color32 = Color32::from_rgb(0x2A, 0x30, 0x45);
const TEXT: Color32 = Color32::from_rgb(0xE6, 0xE9, 0xF2);
const TEXT_DIM: Color32 = Color32::from_rgb(0x8A, 0x93, 0xA8);
const PRIMARY_SOFT: Color32 = Color32::from_rgb(0xB9, 0xBE, 0xFF);
const PRIMARY_CONTAINER: Color32 = Color32::from_rgb(0x3A, 0x42, 0xC9);
const ON_PRIMARY: Color32 = Color32::from_rgb(0xE2, 0xE4, 0xFF);
const DANGER: Color32 = Color32::from_rgb(0xFF, 0x8A, 0x8A);

/// 失败页停留多久就自动回主界面（v0.5.7，用户要求）。
///
/// 连不上时人往往只是瞥一眼，不想再点一次「返回」；5 秒够看清原因，又不至于
/// 把界面卡在那儿等手动操作。想马上重试的点「重试」，想久看的手动按 Esc 也行。
const FAIL_LINGER: std::time::Duration = std::time::Duration::from_secs(5);

/// 把界面主题调成服务端/安卓客户端那样的深色风格。
/// 同时给 light/dark 两套样式都刷上（并强制深色），避免系统浅色主题下
/// 面板、输入框回到白底。
fn install_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.dark_mode = true;
        v.override_text_color = Some(TEXT);
        v.panel_fill = BG;
        v.window_fill = SURFACE_LOW;
        v.extreme_bg_color = BG;
        v.faint_bg_color = SURFACE;
        v.selection.bg_fill = PRIMARY_CONTAINER;
        v.selection.stroke = egui::Stroke::NONE;
        v.hyperlink_color = PRIMARY_SOFT;
        v.window_corner_radius = 14.0.into();
        v.menu_corner_radius = 12.0.into();
        v.widgets.noninteractive.bg_fill = SURFACE_LOW;
        v.widgets.noninteractive.fg_stroke.color = TEXT;
        v.widgets.noninteractive.bg_stroke.color = OUTLINE;
        v.widgets.inactive.bg_fill = SURFACE;
        v.widgets.inactive.weak_bg_fill = SURFACE;
        v.widgets.inactive.fg_stroke.color = TEXT;
        v.widgets.hovered.bg_fill = SURFACE_HIGH;
        v.widgets.hovered.weak_bg_fill = SURFACE_HIGH;
        v.widgets.hovered.fg_stroke.color = Color32::WHITE;
        v.widgets.active.bg_fill = PRIMARY_CONTAINER;
        v.widgets.active.weak_bg_fill = PRIMARY_CONTAINER;
        v.widgets.active.fg_stroke.color = ON_PRIMARY;
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
            w.corner_radius = 10.0.into();
        }
        style.spacing.button_padding = egui::vec2(14.0, 7.0);
        style.spacing.item_spacing = egui::vec2(10.0, 8.0);
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional(20.0),
        );
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::proportional(14.5),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::proportional(14.5),
        );
    });
}

/// 圆角的蓝→紫渐变矩形（egui 自带的渐变是直角的，这里手工扇形网格画圆角）。
fn gradient_rounded(ui: &egui::Ui, rect: egui::Rect, radius: f32, from: Color32, to: Color32) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let seg = 10.0_f32;
    // 四个角各采 10 段圆弧，按逆时针拼出完整轮廓（y 轴向下，角度从 +x 起）。
    let corners = [
        (rect.left() + r, rect.top() + r, 180.0, 270.0),
        (rect.right() - r, rect.top() + r, 270.0, 360.0),
        (rect.right() - r, rect.bottom() - r, 0.0, 90.0),
        (rect.left() + r, rect.bottom() - r, 90.0, 180.0),
    ];
    let mut path = Vec::new();
    for (cx, cy, a0, a1) in corners {
        for i in 0..=seg as u32 {
            let a = (a0 + (a1 - a0) * i as f32 / seg).to_radians();
            path.push(egui::pos2(cx + r * a.cos(), cy + r * a.sin()));
        }
    }
    let mut mesh = egui::epaint::Mesh::default();
    mesh.vertices.push(egui::epaint::Vertex::untextured(
        rect.center(),
        lerp_color(from, to, 0.5),
    ));
    for p in &path {
        let t = ((p.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        mesh.vertices.push(egui::epaint::Vertex::untextured(*p, lerp_color(from, to, t)));
    }
    let n = path.len() as u32;
    for i in 0..n {
        mesh.indices.extend([0, 1 + i, 1 + (i + 1) % n]);
    }
    ui.painter().add(egui::Shape::mesh(mesh));
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(mix(a.r(), b.r()), mix(a.g(), b.g()), mix(a.b(), b.b()))
}

/// 安卓客户端 SectionCard 的桌面版：圆角卡片 + 图标方块 + 标题/副标题 + 内容。
fn section_card(
    ui: &mut egui::Ui,
    icon: &str,
    title: &str,
    subtitle: &str,
    content: impl FnOnce(&mut egui::Ui),
) {
    egui::Frame::default()
        .fill(SURFACE_LOW)
        .corner_radius(18.0)
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                egui::Frame::default()
                    .fill(PRIMARY_CONTAINER)
                    .corner_radius(11.0)
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(icon)
                                .size(17.0)
                                .color(ON_PRIMARY),
                        );
                    });
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(title).strong().size(16.0));
                    ui.label(
                        egui::RichText::new(subtitle)
                            .size(12.0)
                            .color(TEXT_DIM),
                    );
                });
            });
            ui.add_space(6.0);
            content(ui);
        });
    ui.add_space(12.0);
}

/// 主按钮（品牌蓝紫色，白字）。
fn primary_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(text).strong().color(Color32::WHITE))
        .fill(ACCENT)
        .corner_radius(10.0)
        .min_size(egui::vec2(96.0, 34.0))
}

/// 次按钮（深灰底）。
fn ghost_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(text)
        .fill(SURFACE_HIGH)
        .corner_radius(10.0)
}

// ---------------------------------------------------------------------------
// 键盘转发：把 egui 的输入事件翻译成 X11 keysym（协议与安卓软键盘一致）。
// ---------------------------------------------------------------------------

/// Unicode 键盘符号：<=0xFF 直接用 Latin-1，否则 0x0100_0000 + 码点。
/// 主机端走 KEYEVENTF_UNICODE 注入，大小写、符号、中文都能精确输入。
use crate::hosts::{fingerprint_hex, HostBook};
use crate::net::{self, Host, Session};
use crate::protocol::{
    ClientHello, DEFAULT_PORT, FLAG_CURSOR_CHANNEL, FLAG_CURSOR_OVERLAY, FLAG_UDP_INPUT,
    FLAG_UDP_VIDEO, SCREEN_AUTO, VIDEO_OVER_UDP,
};
use crate::tls::{pairing_code, TrustStore};

/// 意外断线后最多自动重连几次（不含最初那次连接）。
const RESUME_ATTEMPTS: u32 = 5;

/// What the background connect thread reports back.
pub enum ConnectEvent {
    /// The host is new: show this pairing code for the user to confirm.
    NeedsTrust { code: String, host: Host, answer: Sender<bool> },
    /// A retry is starting; the window says so instead of looking stuck.
    Retrying { attempt: u32, of: u32 },
    /// Streaming session established, plus what this attempt learned:
    /// the IP that actually answered (with the port that worked: TXT / 域名
    /// 入口可以带自己的非常规端口), the host's certificate fingerprint and
    /// every address the name resolved to (both families).
    Streaming {
        session: Box<Session>,
        reached: String,
        reached_port: u16,
        fingerprint: String,
        resolved: Vec<String>,
    },
    Failed(String),
}

enum Phase {
    /// Host list + manual address entry.
    Home { hosts: Vec<Host>, scanning: bool },
    /// The host's certificate is new; confirm the code shown on the PC too.
    Pairing { code: String, host: Host },
    /// Full-screen black with a spinner while the handshake is being set up
    /// (v0.4.0). The old UI kept the host list on screen, which made a slow
    /// connect look like nothing had happened.
    Connecting { host: Host },
    /// Streaming.
    Streaming { texture: TextureHandle, session: Arc<Session> },
    Failed(String),
}

enum Action {
    Scan,
    Connect(Host),
    ConfirmPairing,
    CancelPairing,
    /// Leave the picture (Esc) or the failure screen: back to the host list.
    Back,
}

/// egui ships only Latin glyphs; without a CJK font every Chinese label turns
/// into tofu boxes. Load the first system font that exists.
fn install_fonts(ctx: &egui::Context) {
    const CANDIDATES: &[&str] = &[
        // Windows: Microsoft YaHei, SimHei, DengXian, SimSun.
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
        // Linux: Noto Sans CJK, WenQuanYi.
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    ];
    let Some(bytes) = CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) else {
        log::warn!("没有找到中文字体，界面上的中文会显示成方块");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    let name = "cjk".to_owned();
    fonts
        .font_data
        .insert(name.clone(), egui::FontData::from_owned(bytes).into());
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push(name.clone());
    }
    ctx.set_fonts(fonts);
}

/// Splits "192.168.1.10", "192.168.1.10:9000", "[v6]:9000"
/// into host and port. 裸 IPv6（多个冒号没括号）整串当地址，不会把尾巴当端口
/// （v0.6.0，与安卓端同一套规则）。
fn split_address(text: &str) -> (String, u16) {
    let t = text.trim();
    if let Some(rest) = t.strip_prefix('[') {
        // 方括号 IPv6：端口在 ] 后面。
        return match rest.split_once(']') {
            Some((host, tail)) => {
                let port = tail
                    .strip_prefix(':')
                    .and_then(|p| p.parse::<u16>().ok())
                    .filter(|p| *p > 0)
                    .unwrap_or(DEFAULT_PORT);
                (format!("[{host}]"), port)
            }
            None => (t.to_string(), DEFAULT_PORT),
        };
    }
    match t.matches(':').count() {
        0 => (t.to_string(), DEFAULT_PORT),
        // 一个冒号 = host:port；多个 = 裸 IPv6，整串是地址。
        1 => match t.rsplit_once(':') {
            Some((host, port)) if !host.is_empty() => match port.parse::<u16>() {
                Ok(p) if p > 0 => (host.to_string(), p),
                _ => (t.to_string(), DEFAULT_PORT),
            },
            _ => (t.to_string(), DEFAULT_PORT),
        },
        _ => (t.to_string(), DEFAULT_PORT),
    }
}

/// 把用户敲的一串地址变成一台主机：尝试顺序从「最近连接」里取（v0.5.6）。
///
/// 一次输入只是「这次点哪儿」，真正的三档入口和顺序在 `HostBook` 里；
/// 新地址就是一个临时记录，连上之后按证书指纹归并。
fn host_for(book: &HostBook, text: &str, name: &str) -> Host {
    let (address, port) = split_address(text);
    let plan = book.order_for(&address, port);
    Host::with_plan(address, port, name, plan)
}

/// `--connect 192.168.1.10` / `--connect=192.168.1.10:9000`: connect right away.
fn auto_connect_arg() -> Option<Host> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        // `--connect` 是给界面用的；`--gui-connect` 只是同一个东西的显式写法，
        // 方便在有窗口的模式下复现「连不上 → 失败页 → 自动回列表」（`--auto-connect`
        // 会被 main 当成无头模式截走）。
        let value = if arg == "--connect" || arg == "--gui-connect" {
            i += 1;
            args.get(i).cloned()
        } else {
            arg.strip_prefix("--connect=")
                .or_else(|| arg.strip_prefix("--gui-connect="))
                .map(str::to_string)
        };
        if let Some(value) = value {
            let value = value.trim().to_string();
            if !value.is_empty() {
                let (address, port) = split_address(&value);
                return Some(Host::new(address, port, "命令行指定"));
            }
        }
        i += 1;
    }
    None
}

pub struct App {
    phase: Phase,
    connect_rx: Option<Receiver<ConnectEvent>>,
    pairing_answer: Option<Sender<bool>>,
    /// Manual host entry, kept outside the phase so the text box can edit it.
    manual: String,
    /// Set while painting; applied after the borrow ends.
    action: Option<Action>,
    pending_reason: Option<String>,
    /// 这次会话结束是主机主动断开（`MSG_BYE`），不是链路故障：不自动重连。
    pending_bye: bool,
    /// Current window size in pixels: the hello asks for exactly this, so the
    /// host's virtual display matches this screen's shape (no letterbox bars).
    window_size: (u16, u16),
    #[allow(dead_code)]
    trust: TrustStore,
    fullscreen: bool,
    /// Host given on the command line, connected on the first frame.
    auto_connect: Option<Host>,
    /// Host of the current/last session; a window resize reconnects to it.
    last_host: Option<Host>,
    /// Time to drop the session and reconnect so the picture matches the new
    /// window shape (set after the window changes size).
    reconnect_at: Option<std::time::Instant>,
    /// Shown on the black connecting screen while a failed attempt is retried.
    retry_note: Option<String>,
    /// 吸附控制条上一帧的屏幕位置：判断鼠标是否悬停在条上（保持展开）。
    bar_rect: Option<egui::Rect>,
    /// Connect deferred until the fullscreen resize has landed, so the first
    /// handshake already asks for the fullscreen shape (no reconnect flash).
    /// Holds the host, the earliest attempt, and the size seen last frame: as
    /// long as the window keeps resizing, the deadline is pushed back.
    pending_connect: Option<(Host, std::time::Instant, (u16, u16))>,
    /// 连过的电脑：一台一条，按证书指纹归并（v0.5.6 观看端，与安卓端同规则）。
    book: HostBook,
    /// 当前会话主机的证书指纹（十六进制），收到地址表时用来认领记录。
    last_fp: String,
    /// 正在改名的那条记录：`(id, 编辑中的名字)`（v0.5.6）。
    renaming: Option<(String, String)>,
    /// 地址明细展开着的那几条记录（v0.6.0）。默认收起只显示主机名，
    /// 点卡片右侧的「▾」展开；进程内记住，不用每次都点一遍。
    expanded_addrs: std::collections::HashSet<String>,
    /// 失败页是什么时候亮起来的（v0.5.7）。到 [`FAIL_LINGER`] 就自动回主界面，
    /// 用户不必再点一次「返回」。
    failed_at: Option<std::time::Instant>,
    /// 是否已经收到第一帧；没有就继续显示黑底转圈。
    got_frame: bool,
    /// 意外断线后的自动重连：主机 + 下一次尝试的时刻。
    ///
    /// 和 `reconnect_at`（窗口尺寸变了要重连）是两回事：那个是用户改了窗口
    /// 形状，这个是链路自己断了。用户按 Esc 或主动断开时会连同 `resume_tries`
    /// 一起清空，所以"掉线自动回来"和"我要退出"不会互相干扰。
    resume: Option<(Host, std::time::Instant)>,
    /// 这一轮自动重连已经试了几次；直接连上时清零。
    resume_tries: u32,
    /// 指针渲染器：形状三角化缓存 + 位图纹理缓存（v0.4.5）。
    cursor_renderer: crate::cursor::CursorRenderer,
    /// 上次画过的指针序号。读线程每收到一条 MSG_CURSOR 就 +1，这里发现
    /// 变了就立刻请求重绘，指针不必等下一个 16 ms 轮询。
    cursor_seen: u64,
    /// 窗口已经收进托盘（v0.4.7）。这时 `ui()` 不再被调用，串流的画面帧
    /// 只能在 `logic()` 里丢掉，否则通道会一直涨。
    hidden: bool,
    /// 要看主机哪一块屏：界面已经不给选了（v0.5.7 改成一次只接一路，
    /// 「哪块屏」这一栏没有意义），一律让主机自己挑一块空闲的。
    /// 键鼠转发（v0.6.1）：指针位置、三个键、滚轮、键盘。
    ///
    /// 里面记着「上一次发到哪」「哪几个键在主机上按着」，所以换会话必须
    /// `reset()`，否则上一路的按下状态会带进新会话。
    remote: crate::remote_input::RemoteInput,
}

/// One-shot handoff from the scan thread.
static SCAN_RESULT: Mutex<Option<Vec<Host>>> = Mutex::new(None);

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        install_theme(&cc.egui_ctx);
        // 托盘线程要用这个 ctx 把窗口叫回来（v0.4.7）。
        crate::tray::attach(&cc.egui_ctx);
        Self {
            phase: Phase::Home { hosts: Vec::new(), scanning: true },
            connect_rx: None,
            pairing_answer: None,
            manual: String::new(),
            action: None,
            pending_reason: None,
            pending_bye: false,
            window_size: (1920, 1080),
            trust: TrustStore::load(),
            fullscreen: false,
            auto_connect: auto_connect_arg(),
            last_host: None,
            reconnect_at: None,
            retry_note: None,
            bar_rect: None,
            pending_connect: None,
            book: HostBook::load(),
            last_fp: String::new(),
            renaming: None,
            expanded_addrs: std::collections::HashSet::new(),
            failed_at: None,
            got_frame: false,
            resume: None,
            resume_tries: 0,
            cursor_renderer: crate::cursor::CursorRenderer::default(),
            cursor_seen: 0,
            hidden: false,
            remote: crate::remote_input::RemoteInput::default(),
        }
    }

    /// 记住连过的地址：去重、新的排最前、最多留 10 个，并保留上次解析结果。
    /// 点下连接就把这一条记进「最近连接」（v0.5.6）：先建临时记录，连上之后
    /// 按证书指纹认领，同一个域名连一次、IPv4 连一次不会分裂成两条。
    fn remember_address(&mut self, host: &Host) {
        self.book.note_attempt(&host.address, host.port);
    }

    /// 连接成功时把这次学到的东西写回去：实际到达的 IP、证书指纹，以及域名
    /// 解析出的两族地址（补齐从没用过的那一族）。
    fn remember_resolved(&mut self, host: &Host, reached: &str, reached_port: u16, resolved: &[String]) {
        self.book.remember_connected(
            &self.last_fp.clone(),
            "",
            &host.address,
            reached_port,
            reached,
            resolved,
        );
    }

    fn start_scan(&mut self) {
        if let Phase::Home { scanning, .. } = &mut self.phase {
            if *scanning {
                return;
            }
            *scanning = true;
        } else {
            return;
        }
        thread::Builder::new().name("scan".into()).spawn(move || {
            let hosts = net::discover(3);
            SCAN_RESULT.lock().unwrap().replace(hosts);
        }).ok();
    }

    /// 点击连接：立刻切到「全屏 + 黑底 + 转圈」，等窗口尺寸稳定后按全屏
    /// 尺寸发起第一次握手（v0.4.0）。以前连接期间仍显示主机列表，慢的时候
    /// 看起来像什么都没发生。
    fn connect_to(&mut self, ctx: &egui::Context, host: Host) {
        self.phase = Phase::Connecting { host: host.clone() };
        self.retry_note = None;
        self.got_frame = false;
        if !self.fullscreen {
            self.set_fullscreen(ctx, true);
        }
        self.pending_connect = Some((
            host,
            std::time::Instant::now() + Duration::from_millis(600),
            self.window_size,
        ));
        ctx.request_repaint();
    }

    fn start_connect(&mut self, host: Host) {
        // 新会话不继承上一路的指针位置和按下状态（v0.6.1）。
        self.remote.reset();
        let (tx, rx) = channel();
        self.connect_rx = Some(rx);
        self.last_host = Some(host.clone());
        let size = self.window_size;
        let screen = SCREEN_AUTO;
        log::info!(
            "连接 {}:{}，按顺序尝试：{}，请求画面 {}x{}",
            host.address,
            host.port,
            host.addresses
                .iter()
                .map(|a| a.shown())
                .collect::<Vec<_>>()
                .join(" → "),
            size.0,
            size.1
        );
        thread::Builder::new().name("connect".into()).spawn(move || {
            run_connect(host, size, screen, tx);
        }).ok();
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, on: bool) {
        if self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        // The picture is a fixed-size virtual display: after a window change,
        // reconnect so it is sent at the new size instead of being stretched.
        if matches!(self.phase, Phase::Streaming { .. }) {
            self.reconnect_at = Some(std::time::Instant::now() + Duration::from_millis(1200));
        }
    }

    fn disconnect(&mut self, reason: Option<String>) {
        let session = match &self.phase {
            Phase::Streaming { session, .. } => Some(session.clone()),
            _ => None,
        };
        if let Some(session) = session {
            // 关之前先把手上的键松开（v0.6.1）：主机那边的键盘状态是全局的，
            // 断开时正好按着左键，桌面上就留下一个卡住的拖拽。
            self.remote.release_all(&session);
            session.close();
        }
        self.remote.reset();
        self.connect_rx = None;
        self.pairing_answer = None;
        self.got_frame = false;
        // 挂起的握手和「窗口变了再连一次」都必须作废，否则按 Esc 回到列表
        // 之后它们还会自己跑起来，把用户又拖进画面（v0.4.3）。
        self.pending_connect = None;
        self.reconnect_at = None;
        // 用户主动断开时把自动重连也一并取消：不然按 Esc 回到列表，几秒后
        // 又会被"掉线重连"拽回全屏，看起来像退不出去（v0.3.36）。
        self.resume = None;
        self.resume_tries = 0;
        match reason {
            Some(reason) => self.fail(reason),
            None => {
                self.phase = Phase::Home { hosts: Vec::new(), scanning: false };
                self.start_scan();
            }
        }
    }

    /// 主机主动结束会话（`MSG_BYE`，v0.3.37）：和用户自己按 Esc 一样收尾，
    /// 区别只在文案。这里绝不能走自动重连 —— 那样「断开连接」按钮就白点了。
    fn end_session(&mut self, reason: String) {
        self.disconnect(Some(reason));
    }

    /// 亮出失败页，并开始 [`FAIL_LINGER`] 倒计时（v0.5.7）。
    ///
    /// 所有「连不上」的出口都走这里，免得某条路径忘了开计时：失败页只在
    /// 屏幕上待 5 秒，然后自己退回主机列表。
    fn fail(&mut self, reason: String) {
        self.failed_at = Some(std::time::Instant::now());
        log::info!("连接失败，{:.0} 秒后自动回主界面：{reason}", FAIL_LINGER.as_secs_f32());
        self.phase = Phase::Failed(reason);
    }

    /// 会话意外结束（主机那边断了、网抖了、主机在重建采集）：关掉旧会话，
    /// 排一次带退避的自动重连，而不是直接把用户扔回主机列表。
    ///
    /// 退避序列 0.8 / 1.2 / 1.8 / 2.7 / 4 秒。短抖动第一两次就回来了；主机
    /// 正在重启（要十几秒）时也不至于每 0.8 秒撞一次门。5 次都接不回来才
    /// 报错——那时候是真的有问题，让用户看见比无限转圈好。
    fn schedule_resume(&mut self, reason: String) {
        if let Phase::Streaming { session, .. } = &self.phase {
            session.close();
        }
        self.connect_rx = None;
        self.pairing_answer = None;
        self.got_frame = false;
        self.pending_connect = None;
        self.reconnect_at = None;
        let Some(host) = self.last_host.clone() else {
            self.fail(reason);
            return;
        };
        if self.resume_tries >= RESUME_ATTEMPTS {
            self.resume = None;
            self.retry_note = None;
            let tried = self.resume_tries;
            self.resume_tries = 0;
            self.fail(format!("{reason}（已自动重连 {tried} 次仍失败）"));
            return;
        }
        let delay_ms = (800.0 * 1.5f64.powi(self.resume_tries as i32)) as u64;
        self.resume_tries += 1;
        log::info!(
            "会话中断：{reason}；{:.1} 秒后自动重连（{}/{}）",
            delay_ms as f64 / 1000.0,
            self.resume_tries,
            RESUME_ATTEMPTS
        );
        self.retry_note = Some(format!(
            "连接中断，正在重连（{}/{}）…",
            self.resume_tries, RESUME_ATTEMPTS
        ));
        self.resume = Some((
            host.clone(),
            std::time::Instant::now() + Duration::from_millis(delay_ms),
        ));
        // 停在黑底转圈上，而不是失败页：这一轮还没结束。
        self.phase = Phase::Connecting { host };
    }
}

/// Background thread: probe the host's certificate (pairing on first use),
/// then connect and park until the stream ends.
fn run_connect(host: Host, size: (u16, u16), screen: u8, tx: Sender<ConnectEvent>) {
    // A host that could not start capturing drops the connection right away;
    // that is often transient (a previous session's capture shutting down,
    // the virtual display still being created), so try a few times.
    const ATTEMPTS: u32 = 3;
    let mut last: Option<anyhow::Error> = None;
    for attempt in 1..=ATTEMPTS {
        match attempt_connect(&host, size, screen, &tx) {
            Ok((session, reached, reached_port, fingerprint, resolved)) => {
                let _ = tx.send(ConnectEvent::Streaming {
                    session: Box::new(session),
                    reached,
                    reached_port,
                    fingerprint,
                    resolved,
                });
                return;
            }
            Err(e) => {
                let transient = e.downcast_ref::<crate::net::EarlyDrop>().is_some();
                log::warn!("第 {attempt} 次连接失败：{e:#}");
                last = Some(e);
                if !transient || attempt == ATTEMPTS {
                    break;
                }
                let _ = tx.send(ConnectEvent::Retrying { attempt: attempt + 1, of: ATTEMPTS });
                std::thread::sleep(Duration::from_millis(1500));
            }
        }
    }
    let text = match last {
        Some(e) => format!("{e:#}"),
        None => "连接失败".to_string(),
    };
    let _ = tx.send(ConnectEvent::Failed(text));
}

fn attempt_connect(
    host: &Host,
    size: (u16, u16),
    screen: u8,
    tx: &Sender<ConnectEvent>,
) -> anyhow::Result<(Session, String, u16, String, Vec<String>)> {
    // 第一次握手只为拿主机的证书指纹。这一步也是唯一要查 DNS 的地方：
    // 顺序按「最近连接」里排好的来（上次成功 → IPv4 → IPv6 → 域名），
    // 并把这次解析到的两族地址都交回去。
    let (fingerprint, reached, reached_port, resolved) = net::probe(host)?;
    let mut trust = TrustStore::load();
    if !trust.is_trusted(&fingerprint) {
        // Tell the UI and wait for its decision before going further.
        let (answer_tx, answer_rx) = channel::<bool>();
        let _ = tx.send(ConnectEvent::NeedsTrust {
            code: pairing_code(&fingerprint),
            host: host.clone(),
            answer: answer_tx,
        });
        let ok = answer_rx
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or(false);
        if !ok {
            anyhow::bail!("已取消连接");
        }
        trust.trust(&fingerprint)?;
    }
    let width = size.0.max(320) & !1;
    let height = size.1.max(240) & !1;
    // The host encodes with software H.264: 60 fps at 1440p or more would just
    // stall. Ask for 30 fps there and give it a little more bitrate.
    let pixels = width as u32 * height as u32;
    let (fps, bitrate_kbps) = if pixels > 2_200_000 { (30, 25_000) } else { (60, 20_000) };
    log::info!("请求画面 {width}x{height} @ {fps} fps, {bitrate_kbps} kbps");
    // 第二次拨号从刚连上的那个地址起：probe 已经试过整张表，不必再来一遍。
    let mut dial = host.clone();
    if !reached.trim().is_empty() {
        dial.addresses
            .insert(0, crate::hosts::HostAddress::from_text(&reached, reached_port));
    }
    net::connect(
        &dial,
        &host.name,
        &ClientHello {
            // Ask for this screen's exact shape: the host's virtual
            // display then matches it and the picture fills the window.
            width,
            height,
            dpi: 96,
            // v0.3.11: mouse stays on UDP - a lost move is one lost event.
            // Video does not: a lost datagram is a broken picture that lasts
            // until the next IDR, so it is served over TCP.
            //
            // v0.4.1: ask for the pointer to be drawn into the frames. This
            // window hides its own cursor while streaming, so the arrow the
            // user sees has to come from the host - otherwise there is no
            // pointer at all (and, on a secondary monitor, none of the
            // pointer's real position either).
            // v0.4.5：指针改走独立通道。OVERLAY 仍然声明 —— 主机只有在
            // 收到 CHANNEL 时才会走通道；两个都带上，旧主机就退回"画进帧"，
            // 新主机则按通道发，不会画出两支。
            flags: FLAG_CURSOR_OVERLAY
                | FLAG_CURSOR_CHANNEL
                | FLAG_UDP_INPUT
                | if VIDEO_OVER_UDP { FLAG_UDP_VIDEO } else { 0 },
            // Explicit values beat the host defaults: a saved 120 fps or an
            // extreme bitrate can make the host's software encoder fail.
            fps,
            bitrate_kbps,
            name: format!(
                "电脑端 {}",
                std::env::var("COMPUTERNAME").unwrap_or_default()
            ),
            device_id: crate::tls::device_id(),
            screen,
        },
    )
    .map(|session| (session, reached, reached_port, fingerprint_hex(&fingerprint), resolved))
}

impl eframe::App for App {
    /// 窗口最小化/收进托盘时 `ui()` 不跑，eframe 改调这里（v0.4.7）。
    ///
    /// 串流的解码线程不会因为我们不看就停下，画面帧会一直往通道里塞；
    /// 这里把它们丢掉，并留一条 250 ms 的慢心跳，恢复窗口时不会先播一串
    /// 过期画面。窗口可见时什么都不做，`ui()` 会接管一切。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.hidden {
            return;
        }
        if let Phase::Streaming { session, .. } = &self.phase {
            while session.frames.try_recv().is_ok() {}
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // 失败页只停 5 秒（v0.5.7）：到点自动退回主机列表，不用再手点一次。
        // 这里同时排一次重绘，否则 egui 在没有输入时会睡过去，计时永远不触发。
        if let Phase::Failed(_) = &self.phase {
            let left = self
                .failed_at
                .map(|at| FAIL_LINGER.saturating_sub(at.elapsed()))
                .unwrap_or_default();
            if left.is_zero() {
                log::info!("失败页停留结束，自动回主界面");
                self.failed_at = None;
                self.disconnect(None);
            } else {
                ctx.request_repaint_after(left);
            }
        }
        // 托盘线程靠这个 ctx 叫窗口回来（每帧一次，第一次之后就写不进去了）。
        crate::tray::attach(&ctx);
        // 「关闭」= 收进托盘（v0.4.7）。副屏是常驻的，点叉往往只是先收起来，
        // 不该顺手把串流也结束掉；想真退出走托盘图标的右键菜单。
        if ctx.input(|i| i.viewport().close_requested()) && !crate::tray::quitting() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.hidden {
                self.hidden = true;
                crate::tray::hide();
                crate::tray::notify_hidden();
                log::info!("窗口收进托盘：串流继续，点托盘图标恢复");
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            return;
        }
        if self.hidden && crate::tray::wants_visible() {
            self.hidden = false;
            log::info!("从托盘恢复窗口");
            // 隐藏期间 winit 会把全屏状态丢掉，串流中的窗口要自己捡回来。
            if self.fullscreen && !ctx.input(|i| i.viewport().fullscreen.unwrap_or(false)) {
                self.set_fullscreen(&ctx, true);
            }
        }
        // 登录窗口固定 900x620 且不可缩放（v0.4.0），界面按这个基准 1:1 绘制。
        // 以前这里按窗口大小改 zoom，窗口固定后只会在 DPI 边界上来回抖。
        // Track the window size so the next connection matches this screen:
        // physical pixels, not points, so a 125%/150% scaled laptop still gets
        // a sharp picture. Never ask for less than 1280x720: virtual display
        // drivers are happiest with standard modes, and a small window can
        // simply scale the picture down.
        let ppp = ctx.pixels_per_point();
        let size = ui.available_rect_before_wrap().size();
        let new_size = (
            ((size.x * ppp).clamp(1280.0, 3840.0) as u16) & !1,
            ((size.y * ppp).clamp(720.0, 2160.0) as u16) & !1,
        );
        if new_size != self.window_size {
            log::info!(
                "窗口 {:.0}x{:.0} 点 × {ppp:.2} = 请求画面 {}x{}（全屏 {}）",
                size.x,
                size.y,
                new_size.0,
                new_size.1,
                self.fullscreen
            );
            self.window_size = new_size;
        }
        // 串流中键鼠都往主机发（v0.6.1），只有 Esc 留在本地当退出键。
        // Esc 的含义见 paint 之后：断开当前会话，回到登录界面（v0.4.3）。
        // Anything that ends the session also leaves fullscreen: otherwise a
        // failure screen would fill the monitor with no way back to the UI.
        // A connect that is still being set up is not an ended session.
        let busy = self.connect_rx.is_some() || self.pending_connect.is_some();
        // 配对也留在全屏里：从全屏退回窗口再进全屏会闪两下，
        // 而配对卡片在一个深色满屏上居中显示反而更清楚。
        if self.fullscreen
            && !matches!(
                self.phase,
                Phase::Streaming { .. } | Phase::Connecting { .. } | Phase::Pairing { .. }
            )
            && !busy
        {
            self.set_fullscreen(&ctx, false);
        }
        if let Some((host, at, last)) = self.pending_connect.clone() {
            if self.window_size != last {
                // Still resizing into fullscreen: ask again a bit later with
                // the new shape, so the first handshake is already correct.
                self.pending_connect = Some((
                    host,
                    std::time::Instant::now() + Duration::from_millis(600),
                    self.window_size,
                ));
                ctx.request_repaint_after(Duration::from_millis(50));
            } else if std::time::Instant::now() >= at {
                self.pending_connect = None;
                self.start_connect(host);
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        self.take_scan_result();
        if let Some(host) = self.auto_connect.take() {
            self.connect_to(&ctx, host);
        }
        if let Some(at) = self.reconnect_at {
            if std::time::Instant::now() >= at {
                self.reconnect_at = None;
                if matches!(self.phase, Phase::Streaming { .. }) {
                    if let Some(host) = self.last_host.clone() {
                        log::info!("窗口尺寸变了，重新连接以匹配画面");
                        self.disconnect(None);
                        // Reconnect at the current shape; don't re-enter
                        // fullscreen here, the user may have pressed Esc.
                        self.start_connect(host);
                    }
                }
            }
        }
        self.poll_connect(&ctx);
        self.poll_frames(&ctx);
        self.paint(ui, &ctx);
        // Esc = 断开当前会话，回到登录界面（v0.4.3）。
        // 屏幕上不再有任何按钮，Esc 是串流时唯一的出路，所以它必须随叫随到：
        // 串流中按、连接中（黑屏转圈、连不上）按，都回到主机列表。
        // Esc 是唯一一个只在本机生效的键（`remote_input` 里显式跳过），
        // 其余键都转发给主机，所以本地拦它不会干扰主机上的程序。
        if matches!(
            self.phase,
            Phase::Streaming { .. } | Phase::Connecting { .. }
        ) && ctx.input(|i| i.key_pressed(egui::Key::Escape))
        {
            log::info!("本地按了 Esc：断开连接，回到登录界面");
            self.action = Some(Action::Back);
        }
        if let Some(action) = self.action.take() {
            self.apply(&ctx, action);
        }
        if let Some(reason) = self.pending_reason.take() {
            if std::mem::take(&mut self.pending_bye) {
                // 主机主动断开：回主机列表并说明原因，绝不重连（v0.3.37）。
                log::info!("主机主动结束会话：{reason}；不自动重连");
                self.end_session(reason);
            } else {
                // v0.3.36：会话意外结束不再直接退回主机列表。网络抖一下、主机
                // 重建采集（duplication lost）、系统进屏保都会走到这里，而用户
                // 此刻正拿着鼠标在副屏上操作 —— 自动接回去比让他重新点一次好。
                self.schedule_resume(reason);
            }
        }

        // 自动重连的驱动：到点就重拨，没到点就按时醒一次（别让转圈停住）。
        if let Some((host, at)) = self.resume.clone() {
            if std::time::Instant::now() >= at {
                self.resume = None;
                log::info!("自动重连（{}/{}）", self.resume_tries, RESUME_ATTEMPTS);
                self.start_connect(host);
            } else {
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        }

        if matches!(self.phase, Phase::Streaming { .. } | Phase::Connecting { .. }) {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl App {
    fn apply(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Scan => self.start_scan(),
            Action::Connect(host) => {
                // 连过的都进「最近连接」：先建临时记录，连上后按指纹归并。
                self.remember_address(&host);
                self.connect_to(ctx, host);
            }
            Action::ConfirmPairing => {
                if let Some(tx) = self.pairing_answer.take() {
                    let _ = tx.send(true);
                }
                // The pairing dialog carries the host to connect to.
                if let Phase::Pairing { host, .. } = &self.phase {
                    let host = host.clone();
                    self.phase = Phase::Home { hosts: Vec::new(), scanning: false };
                    self.connect_to(ctx, host);
                }
            }
            Action::CancelPairing => {
                if let Some(tx) = self.pairing_answer.take() {
                    let _ = tx.send(false);
                }
                self.disconnect(Some("已取消连接".into()));
            }
            Action::Back => {
                // 顺序要紧：先断开，phase 已经不是 Streaming 了，
                // set_fullscreen 才不会顺手排一次「窗口变了重新连接」。
                self.disconnect(None);
                self.set_fullscreen(ctx, false);
            }
        }
    }

    fn take_scan_result(&mut self) {
        let taken = SCAN_RESULT.lock().unwrap().take();
        if let Some(hosts) = taken {
            if let Phase::Home { hosts: h, scanning, .. } = &mut self.phase {
                *h = hosts;
                *scanning = false;
            }
        }
    }

    fn poll_connect(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.connect_rx else { return };
        match rx.try_recv() {
            Ok(ConnectEvent::NeedsTrust { code, host, answer }) => {
                self.retry_note = None;
                self.pairing_answer = Some(answer);
                self.phase = Phase::Pairing { code, host };
                self.connect_rx = None;
            }
            Ok(ConnectEvent::Retrying { attempt, of }) => {
                self.retry_note = Some(format!("主机刚开始没能采集画面，正在重试（{attempt}/{of}）…"));
            }
            Ok(ConnectEvent::Streaming { session, reached, reached_port, fingerprint, resolved }) => {
                self.retry_note = None;
                // 这次学到的都写回「最近连接」：实际到达的 IP（带它自己的端口）、
                // 指纹、域名解析出的两族地址（与安卓端同一套规则）。
                self.last_fp = fingerprint;
                if let Some(host) = self.last_host.clone() {
                    self.remember_resolved(&host, &reached, reached_port, &resolved);
                }
                // The texture starts at the negotiated size; frames overwrite it.
                let (w, h) = (
                    session.hello.width.max(16) as usize,
                    session.hello.height.max(16) as usize,
                );
                log::info!("画面协商尺寸 {w}x{h}");
                let texture = ctx.load_texture(
                    "video",
                    ColorImage::filled([w, h], Color32::BLACK),
                    TextureOptions::LINEAR,
                );
                self.phase = Phase::Streaming { texture, session: Arc::new(*session) };
                self.connect_rx = None;
                self.got_frame = false;
                // 这一轮自动重连接上了：计数归零，下次断线还能再试满次数。
                self.resume = None;
                self.resume_tries = 0;
            }
            Ok(ConnectEvent::Failed(e)) => {
                self.retry_note = None;
                self.connect_rx = None;
                // 重连途中又失败（主机还在重启、虚拟显示器还没就绪）：不退回
                // 列表，按同一套退避再排一次，直到次数用完。
                if self.resume_tries > 0 && self.resume_tries < RESUME_ATTEMPTS {
                    self.schedule_resume(e);
                    return;
                }
                self.resume = None;
                self.resume_tries = 0;
                self.fail(e);
            }
            Err(_) => {}
        }
    }

    fn poll_frames(&mut self, ctx: &egui::Context) {
        let Phase::Streaming { texture, session } = &mut self.phase else { return };
        let mut newest: Option<crate::decode::VideoFrame> = None;
        while let Ok(frame) = session.frames.try_recv() {
            newest = Some(frame);
        }
        if let Some(frame) = newest {
            texture.set(
                ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba),
                TextureOptions::LINEAR,
            );
            // 第一帧到了：转圈可以收起来（v0.4.0）。
            self.got_frame = true;
        }
        if session.closed.load(Ordering::Relaxed) {
            if session.host_bye.load(Ordering::Relaxed) {
                // 主机主动结束：这是用户意图，不是故障（v0.3.37 / v0.6.5）。
                self.pending_bye = true;
                self.pending_reason = Some(
                    if session.host_taken_over.load(Ordering::Relaxed) {
                        "连接已切换到新设备"
                    } else {
                        "电脑已断开连接"
                    }
                    .into(),
                );
            } else {
                // 中性文案：可能是主机停了推流，也可能是链路自己断了 ——
                // 观看端只看到 EOF。具体原因写在 viewer.log 里（v0.3.36）。
                self.pending_reason = Some("与主机的连接中断".into());
            }
        }
        // 指针动了就立刻重绘。视频静止时画面本来也会按 16 ms 重绘，但指针
        // 报文比帧快，等轮询会多压一帧的延迟（v0.4.5）。
        let seq = session.cursor_seq.load(Ordering::Relaxed);
        if seq != self.cursor_seen {
            self.cursor_seen = seq;
            ctx.request_repaint();
        }
    }

    fn paint(&mut self, ui_root: &mut egui::Ui, ctx: &egui::Context) {
        let mut action: Option<Action> = None;
        // 连接中/串流中都不要标题栏：整块屏幕留给画面
        // （v0.4.0）。以前串流要满屏，连接中却还显示列表，慢的时候像卡住。
        let wired = matches!(
            self.phase,
            Phase::Streaming { .. } | Phase::Connecting { .. }
        );

        if !wired {
            egui::Panel::top("status").show(ui_root, |ui| {
                ui.horizontal(|ui| {
                    // 标题"Extendo 副屏"已在窗口标题栏里，这里不再重复。
                    match &self.phase {
                        Phase::Home { scanning, .. } => {
                            ui.label(if *scanning { "🔍 正在搜索电脑…" } else { "🏠 选择要显示的电脑" });
                        }
                        Phase::Pairing { .. } => {
                            ui.label("🔑 第一次连接：请核对电脑上显示的配对码");
                        }
                        Phase::Failed(e) => {
                            ui.label(egui::RichText::new(format!("⚠ {e}")).color(Color32::from_rgb(0xff, 0x70, 0x70)));
                        }
                        Phase::Connecting { .. } | Phase::Streaming { .. } => {}
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("🔍 搜索").clicked() {
                            action = Some(Action::Scan);
                        }
                    });
                });
            });
        }

        // Home needs the manual entry, which lives outside the phase.
        let home = match &self.phase {
            Phase::Home { hosts, scanning } => Some((hosts.clone(), *scanning)),
            _ => None,
        };
        if let Some((hosts, scanning)) = home {
            egui::CentralPanel::default().show(ui_root, |ui| {
                // 与 App 主屏一致：内容限宽居中，宽度跟随窗口。
                let width = (ui.available_width() * 0.9).min(720.0);
                // 最近连接一多就要能往下翻（v0.5.7）：窗口固定 900x620 且不可缩放，
                // 卡片堆到窗口外就再也点不到了。
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                    ui.vertical_centered_justified(|ui| {
                        ui.set_max_width(width);
                        ui.add_space(14.0);

                        // —— Hero 渐变卡片（对应 App 首页的 Hero）——
                        let (hero, _) =
                            ui.allocate_exact_size(egui::vec2(width, 104.0), egui::Sense::hover());
                        gradient_rounded(ui, hero, 22.0, BRAND_BLUE, BRAND_VIOLET);
                        ui.scope_builder(
                            egui::UiBuilder::new()
                                .max_rect(hero.shrink2(egui::vec2(22.0, 14.0))),
                            |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("🖥")
                                            .size(34.0)
                                            .color(Color32::WHITE),
                                    );
                                    ui.add_space(10.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("把这台电脑用作 Extendo 副屏")
                                                .strong()
                                                .size(17.5)
                                                .color(Color32::WHITE),
                                        );
                                        ui.label(
                                            egui::RichText::new(
                                                "连上后自动全屏，鼠标和键盘直接转发到主机；按 Esc 退出。",
                                            )
                                            .size(12.5)
                                            .color(Color32::from_white_alpha(217)),
                                        );
                                    });
                                });
                            },
                        );
                        ui.add_space(6.0);

                        // —— 手动连接卡片 ——
                        section_card(ui, "⌨", "手动连接", "输入电脑的 IP 地址，可带端口（默认 52020）", |ui| {
                            ui.horizontal(|ui| {
                                let edit = ui.add_sized(
                                    [ui.available_width() - 100.0, 32.0],
                                    egui::TextEdit::singleline(&mut self.manual)
                                        .hint_text("192.168.1.10"),
                                );
                                let address = self.manual.trim().to_string();
                                let entered =
                                    edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                let clicked = ui
                                    .add_enabled(!address.is_empty(), primary_button("连接"))
                                    .clicked();
                                if !address.is_empty() && (entered || clicked) {
                                    action = Some(Action::Connect(host_for(
                                        &self.book,
                                        &address,
                                        "手动输入",
                                    )));
                                }
                            });
                            ui.label(
                                egui::RichText::new(
                                    "输入 IP 或域名，回车即连。连过的电脑会在下面合成一条，按「上次成功 → IPv4 → IPv6 → 域名」的顺序试。",
                                )
                                .size(12.0)
                                .color(TEXT_DIM),
                            );
                        });

                        // —— 最近连接卡片：一台电脑一条（v0.5.6）——
                        let rows = self.book.rows();
                        if !rows.is_empty() {
                            section_card(
                                ui,
                                "🕘",
                                "最近连接",
                                "一台电脑一条；点一下直接连，「更多」里可以改名或删除",
                                |ui| {
                                    let mut connect: Option<Host> = None;
                                    let mut forget: Option<String> = None;
                                    for entry in &rows {
                                        let plan = entry.attempt_order();
                                        let order_text = plan
                                            .iter()
                                            .map(|a| a.shown())
                                            .collect::<Vec<_>>()
                                            .join(" → ");
                                        // 地址明细默认收起（v0.6.0），点「▾」展开。
                                        let id = entry.id();
                                        let expanded = self.expanded_addrs.contains(&id);
                                        ui.horizontal(|ui| {
                                            let btn = egui::Button::new(
                                                egui::RichText::new(entry.title()).size(14.0),
                                            )
                                            .fill(SURFACE)
                                            .corner_radius(9.0)
                                            .min_size(egui::vec2(ui.available_width() - 96.0, 32.0));
                                            let hint = format!("点击连接，按这个顺序试：{order_text}");
                                            if ui.add(btn).on_hover_text(&hint).clicked() {
                                                connect = Some(Host::with_plan(
                                                    entry
                                                        .addresses
                                                        .first()
                                                        .map(|a| a.value.clone())
                                                        .unwrap_or_default(),
                                                    entry.addresses.first().map(|a| a.port).unwrap_or(DEFAULT_PORT),
                                                    entry.title(),
                                                    plan.clone(),
                                                ));
                                            }
                                            let toggle = egui::Button::new(
                                                egui::RichText::new(if expanded { "▴" } else { "▾" }).size(12.0),
                                            )
                                            .fill(SURFACE)
                                            .corner_radius(9.0);
                                            if ui
                                                .add(toggle)
                                                .on_hover_text(if expanded { "收起地址明细" } else { "展开地址明细" })
                                                .clicked()
                                            {
                                                if expanded {
                                                    self.expanded_addrs.remove(&id);
                                                } else {
                                                    self.expanded_addrs.insert(id.clone());
                                                }
                                            }
                                            ui.menu_button(egui::RichText::new("更多").size(12.0), |ui| {
                                                if ui.button("改名").clicked() {
                                                    self.renaming =
                                                        Some((entry.id(), entry.title()));
                                                    ui.close();
                                                }
                                                if ui.button("删除这台电脑").clicked() {
                                                    forget = Some(entry.id());
                                                    ui.close();
                                                }
                                            });
                                        });
                                        if expanded {
                                            ui.label(
                                                egui::RichText::new(entry.address_line())
                                                    .size(11.5)
                                                    .color(TEXT_DIM),
                                            );
                                        }
                                        ui.add_space(4.0);
                                    }
                                    if let Some(id) = forget {
                                        self.book.forget(&id);
                                    }
                                    if let Some(host) = connect {
                                        action = Some(Action::Connect(host));
                                    }
                                },
                            );
                        }

                        // —— 发现的电脑卡片 ——
                        section_card(
                            ui,
                            "📡",
                            "同一网络里的电脑",
                            if scanning { "正在搜索…" } else { "点击任意一台即可连接" },
                            |ui| {
                                if hosts.is_empty() {
                                    ui.label(
                                        egui::RichText::new(if scanning {
                                            "正在搜索，稍等一下…"
                                        } else {
                                            "（还没有发现主机；确认电脑端 Extendo 已打开，且和这台电脑在同一网络）"
                                        })
                                        .size(13.0)
                                        .color(TEXT_DIM),
                                    );
                                } else {
                                    for host in hosts {
                                        let btn = egui::Button::new(
                                            egui::RichText::new(format!("🖥  {}", host.label()))
                                                .size(15.0),
                                        )
                                        .fill(SURFACE)
                                        .corner_radius(10.0)
                                        .min_size(egui::vec2(ui.available_width(), 38.0));
                                        if ui.add(btn).clicked() {
                                            let wired = host_for(&self.book, &host.address, &host.name);
                                            action = Some(Action::Connect(wired));
                                        }
                                    }
                                }
                            },
                        );
                    });
                    });
            });
        }

        if let Phase::Pairing { code, host } = &self.phase {
            let (code, host) = (code.clone(), host.clone());
            egui::CentralPanel::default().show(ui_root, |ui| {
                ui.vertical_centered(|ui| {
                    ui.set_max_width(420.0);
                    ui.add_space(36.0);
                    egui::Frame::default()
                        .fill(SURFACE_LOW)
                        .corner_radius(20.0)
                        .inner_margin(24.0)
                        .show(ui, |ui| {
                            ui.set_max_width(340.0);
                            ui.vertical_centered(|ui| {
                                ui.label(egui::RichText::new("🔑").size(30.0));
                                ui.label(
                                    egui::RichText::new("第一次连接这台电脑")
                                        .strong()
                                        .size(17.0),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "请在电脑端的 Extendo 窗口里查看配对码，两边一致才点确认。",
                                    )
                                    .size(12.5)
                                    .color(TEXT_DIM),
                                );
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(code)
                                        .size(40.0)
                                        .strong()
                                        .color(PRIMARY_SOFT),
                                );
                                ui.add_space(10.0);
                                ui.horizontal(|ui| {
                                    if ui.add(primary_button("✅ 信任并连接")).clicked() {
                                        action = Some(Action::ConfirmPairing);
                                    }
                                    if ui.add(ghost_button("取消")).clicked() {
                                        action = Some(Action::CancelPairing);
                                    }
                                });
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "目标：{}:{}",
                                        host.address, host.port
                                    ))
                                    .size(12.0)
                                    .color(TEXT_DIM),
                                );
                            });
                        });
                });
            });
        }

        // —— 改名（v0.5.6）：一台电脑一个名字，落盘到 hosts_v2.json ——
        if let Some((id, mut text)) = self.renaming.take() {
            let mut commit = false;
            let mut keep = true;
            egui::Window::new("给这台电脑起个名字")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                .show(&ctx, |ui| {
                    ui.set_width(300.0);
                    let edit =
                        ui.add(egui::TextEdit::singleline(&mut text).hint_text("例如 客厅台式机"));
                    edit.request_focus();
                    if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        commit = true;
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存").clicked() {
                            commit = true;
                        }
                        if ui.button("取消").clicked() {
                            keep = false;
                        }
                    });
                });
            if commit {
                self.book.rename(&id, &text);
            } else if keep {
                self.renaming = Some((id, text));
            }
        }

        // 先把这一路会话和外层借用分开：下面既要往会话里送输入（&mut self），
        // 又要读 self 的其它字段，边借边改是过不了 borrowck 的。
        let streaming = match &self.phase {
            Phase::Streaming { texture, session } => Some((texture.clone(), session.clone())),
            _ => None,
        };
        if let Some((texture, session)) = streaming {
            let got_frame = self.got_frame;

            // 主机自报的地址表（v0.5.6）：紧接着 server hello 来一条，取走写进
            // 「最近连接」，把从没用过的那一族补齐。只在收到的那一帧发生一次。
            if let Some((model, list)) = session.take_host_addrs() {
                let fp = self.last_fp.clone();
                if let Some(host) = self.last_host.clone() {
                    self.book
                        .apply_host_addrs(&fp, &model, &host.address, host.port, &list);
                }
            }

            // —— 本地指针：屏幕上永远只留一支 ——
            // v0.4.5 起指针走独立通道，由下面自己画；系统光标一律藏起来，
            // 否则会多出一支「本机鼠标」和画面里的箭头打架。
            ctx.set_cursor_icon(egui::CursorIcon::None);

            // 画面矩形由 `cursor::fit_rect` 算（v0.4.6）。
            //
            // 以前用 `ui.add(Image)` 再把 `Response::rect` 当画面矩形，指针一直
            // 偏：`centered_and_justified` 是两端 justify 的布局，控件分到的是
            // 整个面板，`Response::rect` 返回的也是整个面板，而画面实际居中画在
            // 中间一条（上下留黑边）。指针按面板高度换算，越靠下偏得越多。
            //
            // 现在画面用 painter 贴在 `fit_rect` 算出的矩形里，「画在哪」和
            // 「指针映到哪」是同一个值，偏移从根上消失。
            let (image_rect, video_resp) = egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(Color32::BLACK))
                .show(ui_root, |ui| {
                    let rect = crate::cursor::fit_rect(ui.max_rect(), texture.size_vec2());
                    ui.painter().image(
                        texture.id(),
                        rect,
                        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    // 整块画面收键鼠（v0.6.1）。以前这里什么都没有，所以观看端
                    // 是纯看的：笔记本接上去只能看画面，动不了主机的指针。
                    let resp = ui.interact(
                        rect,
                        egui::Id::new("extendo_video_input"),
                        egui::Sense::click_and_drag(),
                    );
                    (rect, resp)
                })
                .inner;

            // —— 键鼠转发（v0.6.1）——
            // 位置按 image_rect 归一化，与主机的 `move_to` 一一对应；按键松开、
            // 失焦收手这些都在里面处理。
            self.remote.pump(ctx, &video_resp, image_rect, &session);

            // 指针画在画面之上：位置是主机给的归一化坐标，形状是主机给的
            // 编号（1..16 对应 Windows 标准光标），全部本地重绘。
            let pointer = session.cursor.lock().ok().and_then(|slot| slot.clone());
            if let Some(pointer) = pointer {
                let painter = ui_root.layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("extendo_pointer"),
                ));
                self.cursor_renderer
                    .draw(ctx, &painter, image_rect, &pointer);
            }

            if !got_frame {
                egui::Area::new(egui::Id::new("waiting_first_frame"))
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                    .order(egui::Order::Foreground)
                    .interactable(false)
                    .show(ctx, |ui| {
                        ui.add(egui::Spinner::new().size(34.0).color(Color32::WHITE));
                    });
            }
        }

        // —— 连接中：全屏黑底 + 转圈 ——
        // 点了连接就立刻离开列表，握手、配对、等第一帧都在这里等，
        // 免得慢的时候看起来像什么都没发生（v0.4.0）。
        if let Phase::Connecting { host } = &self.phase {
            let target = if host.name.is_empty() {
                host.address.clone()
            } else {
                format!("{}  ·  {}:{}", host.name, host.address, host.port)
            };
            let note = self.retry_note.clone();
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(Color32::BLACK))
                .show(ui_root, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(ui.available_height() * 0.36);
                        ui.add(egui::Spinner::new().size(38.0).color(Color32::from_rgb(0x8A, 0x93, 0xA8)));
                        ui.add_space(16.0);
                        ui.label(egui::RichText::new("正在连接…").size(15.0).color(TEXT));
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(target).size(12.5).color(TEXT_DIM));
                        if let Some(note) = note {
                            ui.add_space(10.0);
                            ui.label(egui::RichText::new(note).size(12.0).color(TEXT_DIM));
                        }
                    });
                });
        }

        if let Phase::Failed(e) = &self.phase {
            let e = e.clone();
            // 还剩几秒自动返回；失败页刚亮起时 `failed_at` 一定有值，取不到就
            // 当作「马上走」，不显示倒计时。
            let left = self
                .failed_at
                .map(|at| FAIL_LINGER.saturating_sub(at.elapsed()));
            egui::CentralPanel::default().show(ui_root, |ui| {
                ui.vertical_centered(|ui| {
                    ui.set_max_width(480.0);
                    ui.add_space(40.0);
                    egui::Frame::default()
                        .fill(SURFACE_LOW)
                        .corner_radius(20.0)
                        .inner_margin(24.0)
                        .show(ui, |ui| {
                            ui.set_max_width(400.0);
                            ui.vertical_centered(|ui| {
                                ui.label(egui::RichText::new("⚠").size(28.0).color(DANGER));
                                ui.label(egui::RichText::new("连接失败").strong().size(17.0));
                                ui.add_space(4.0);
                                ui.label(egui::RichText::new(e).size(13.0).color(TEXT_DIM));
                                if let Some(left) = left {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{} 秒后自动返回",
                                            left.as_secs() + 1
                                        ))
                                        .size(12.0)
                                        .color(TEXT_DIM),
                                    );
                                }
                                ui.add_space(10.0);
                                if ui.add(primary_button("重试")).clicked() {
                                    action = Some(Action::Back);
                                }
                            });
                        });
                });
            });
        }

        self.action = action;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_address_forms() {
        // 普通形态
        assert_eq!(split_address("192.168.1.10"), ("192.168.1.10".into(), DEFAULT_PORT));
        assert_eq!(split_address("192.168.1.10:9000"), ("192.168.1.10".into(), 9000));
        // 裸 IPv6：整串是地址，尾巴不会被当端口（v0.6.0 修复）
        assert_eq!(split_address("2001:db8::61"), ("2001:db8::61".into(), DEFAULT_PORT));
        assert_eq!(
            split_address("2001:db8:0:0:0:0:0:61"),
            ("2001:db8:0:0:0:0:0:61".into(), DEFAULT_PORT)
        );
        // 方括号 IPv6 带端口
        assert_eq!(split_address("[2001:db8::1]:52020"), ("[2001:db8::1]".into(), 52020));
        assert_eq!(split_address("[2001:db8::1]"), ("[2001:db8::1]".into(), DEFAULT_PORT));
        // 端口不是数字：整串当地址回落默认端口
        assert_eq!(split_address("pc.example.com:abc"), ("pc.example.com:abc".into(), DEFAULT_PORT));
    }

    #[test]
    fn kind_ranks_v4_v6_name_in_order() {
        use crate::hosts::{AddressKind, HostAddress};
        let order = [
            HostAddress::new(AddressKind::Name, "pc.example.com", 80),
            HostAddress::new(AddressKind::Ipv6, "2001:db8::1", 80),
            HostAddress::new(AddressKind::Ipv4, "192.168.1.5", 80),
        ];
        let mut v = order.to_vec();
        v.sort_by(|a, b| a.kind.cmp(&b.kind));
        assert_eq!(v[0].kind, AddressKind::Ipv4);
        assert_eq!(v[1].kind, AddressKind::Ipv6);
        assert_eq!(v[2].kind, AddressKind::Name);
    }
}
