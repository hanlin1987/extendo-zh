//! Desktop window: status, connection help, settings and file transfer.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Stroke, Ui, Vec2,
};

use crate::backend::{self, Mode};
use crate::files::human_size;
use crate::state::{
    AdbDevice, CodecPref, PairingDecision, SessionCommand, Shared, TransferState,
};
use crate::{mirror, storage};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Screen,
    Mirror,
    Storage,
    Shortcuts,
}

pub fn run(shared: Arc<Shared>) -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Extendo")
            .with_app_id("extendo")
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../../assets/extendo-256.png"))
                    .unwrap_or_default(),
            )
            .with_inner_size([580.0, 860.0])
            .with_min_inner_size([440.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Extendo",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, shared)))),
    )
}

struct Palette {
    bg: Color32,
    card: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    good: Color32,
    warn: Color32,
    bad: Color32,
}

const DARK: Palette = Palette {
    bg: Color32::from_rgb(0x0f, 0x11, 0x17),
    card: Color32::from_rgb(0x1a, 0x1e, 0x2b),
    border: Color32::from_rgb(0x2a, 0x30, 0x45),
    text: Color32::from_rgb(0xe6, 0xe9, 0xf2),
    muted: Color32::from_rgb(0x8a, 0x93, 0xa8),
    accent: Color32::from_rgb(0x4f, 0x8c, 0xff),
    good: Color32::from_rgb(0x3d, 0xd6, 0x8c),
    warn: Color32::from_rgb(0xff, 0xb5, 0x47),
    bad: Color32::from_rgb(0xff, 0x5c, 0x5c),
};

const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(0xf3, 0xf5, 0xfa),
    card: Color32::WHITE,
    border: Color32::from_rgb(0xe2, 0xe6, 0xef),
    text: Color32::from_rgb(0x1a, 0x1f, 0x2c),
    muted: Color32::from_rgb(0x6b, 0x73, 0x85),
    accent: Color32::from_rgb(0x2f, 0x6f, 0xeb),
    good: Color32::from_rgb(0x1f, 0xa9, 0x6a),
    warn: Color32::from_rgb(0xd9, 0x8a, 0x10),
    bad: Color32::from_rgb(0xd9, 0x3b, 0x3b),
};

const SCALES: [(f32, &str); 6] = [
    (1.0, "100%"),
    (1.25, "125%"),
    (1.5, "150%"),
    (1.75, "175%"),
    (2.0, "200%"),
    (2.5, "250%"),
];

struct App {
    shared: Arc<Shared>,
    /// (value, label) for the monitor picker.
    monitors: Vec<(String, String)>,
    addresses: Vec<IpAddr>,
    addresses_at: Instant,
    host_name: String,
    applied_dark: Option<bool>,
    logo: Option<egui::TextureHandle>,
    tab: Tab,
    /// Device id of the pairing request we already raised the window for.
    pairing_seen: Option<String>,
    /// Text fields.
    mirror_address: String,
    mirror_pair_code: String,
    storage_address: String,
    /// Why the login entry could not be written, shown under its checkbox.
    login_error: Option<String>,
    /// 窗口已经收进托盘（隐藏，不销毁）。
    ///
    /// 点叉时**不能**真的把窗口销毁：winit 0.30 每个进程只允许创建一次事件
    /// 循环（`EVENT_LOOP_CREATED`），销毁之后再 `run_native` 必然返回
    /// `RecreationAttempt`，托盘就再也叫不出窗口了。改成隐藏之后，
    /// 托盘点击由 Win32 的 ShowWindow 把同一个窗口显示出来。
    hidden_to_tray: bool,
}

/// Registers a CJK font so the Chinese interface has real glyphs instead of
/// empty boxes. Uses the first font that can be read; harmless when none exists.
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

impl App {
    fn new(cc: &eframe::CreationContext<'_>, shared: Arc<Shared>) -> Self {
        install_fonts(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        shared.set_repaint(move || ctx.request_repaint());
        crate::background::set_window(Some(cc.egui_ctx.clone()));
        shared
            .has_gui
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Self {
            shared,
            monitors: monitor_choices(),
            addresses: local_addresses(),
            addresses_at: Instant::now(),
            host_name: crate::discovery::host_name(),
            applied_dark: None,
            logo: load_logo(&cc.egui_ctx),
            // SMON_TAB=mirror|storage|shortcuts opens that tab (for screenshots).
            tab: match std::env::var("SMON_TAB").as_deref() {
                Ok("mirror") => Tab::Mirror,
                Ok("storage") => Tab::Storage,
                Ok("shortcuts") => Tab::Shortcuts,
                _ => Tab::Screen,
            },
            mirror_address: String::new(),
            mirror_pair_code: String::new(),
            storage_address: String::new(),
            pairing_seen: None,
            login_error: None,
            hidden_to_tray: false,
        }
    }

    fn palette(&self) -> &'static Palette {
        if self.shared.settings().dark_theme {
            &DARK
        } else {
            &LIGHT
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        let dark = self.shared.settings().dark_theme;
        if self.applied_dark == Some(dark) {
            return;
        }
        self.applied_dark = Some(dark);
        let p = self.palette();
        let mut visuals = if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        visuals.panel_fill = p.bg;
        visuals.window_fill = p.card;
        visuals.extreme_bg_color = if dark {
            Color32::from_rgb(0x12, 0x15, 0x1f)
        } else {
            Color32::from_rgb(0xee, 0xf1, 0xf7)
        };
        visuals.selection.bg_fill = p.accent;
        visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        visuals.hyperlink_color = p.accent;
        let radius = CornerRadius::same(8);
        for w in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            w.corner_radius = radius;
        }
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
        visuals.widgets.inactive.weak_bg_fill = if dark {
            Color32::from_rgb(0x25, 0x2a, 0x3b)
        } else {
            Color32::from_rgb(0xe9, 0xed, 0xf5)
        };
        visuals.widgets.hovered.weak_bg_fill = if dark {
            Color32::from_rgb(0x2f, 0x35, 0x4a)
        } else {
            Color32::from_rgb(0xdd, 0xe3, 0xef)
        };
        let theme = if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        ctx.set_theme(theme);
        ctx.set_visuals_of(theme, visuals);
        ctx.all_styles_mut(|s| {
            s.spacing.item_spacing = Vec2::new(10.0, 8.0);
            s.spacing.button_padding = Vec2::new(14.0, 7.0);
            s.spacing.interact_size.y = 30.0;
        });
    }

    fn card(&mut self, ui: &mut Ui, title: &str, add: impl FnOnce(&mut Self, &mut Ui)) {
        let p = self.palette();
        Frame::default()
            .fill(p.card)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(14))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).size(13.0).color(p.muted).strong());
                ui.add_space(6.0);
                add(self, ui);
            });
        ui.add_space(12.0);
    }

    fn update_setting(&self, f: impl FnOnce(&mut crate::state::Settings)) {
        let mut s = self.shared.settings.lock().unwrap();
        f(&mut s);
        s.save();
    }

    fn header(&mut self, ui: &mut Ui) {
        let p = self.palette();
        ui.horizontal(|ui| {
            match &self.logo {
                Some(logo) => {
                    ui.add(egui::Image::new((logo.id(), Vec2::splat(44.0))).corner_radius(10));
                }
                None => {
                    ui.label(RichText::new("E").size(26.0).strong().color(p.accent));
                }
            }
            ui.vertical(|ui| {
                ui.label(RichText::new("Extendo").size(22.0).strong().color(p.text));
                ui.label(
                    RichText::new(format!("主机 · {}", self.host_name))
                        .size(13.0)
                        .color(p.muted),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let dark = self.shared.settings().dark_theme;
                // Words, not a sun/moon glyph: the fonts that arrive with
                // Extendo have no pictographs, so the emoji came out as an
                // empty box.
                let label = if dark { "浅色" } else { "深色" };
                if ui
                    .button(RichText::new(label).size(13.0))
                    .on_hover_text("切换主题")
                    .clicked()
                {
                    self.update_setting(|s| s.dark_theme = !dark);
                }
            });
        });
        ui.add_space(14.0);
    }

    fn status_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let status = self.shared.status().clone();
        self.card(ui, "状态", |app, ui| {
            if let Some(err) = &status.server_error {
                pill(ui, "未运行", p.bad);
                ui.add_space(4.0);
                ui.label(RichText::new(err).color(p.bad));
                return;
            }
            if status.viewers.is_empty() {
                pill(ui, "○ 等待设备", p.warn);
                ui.add_space(6.0);
                ui.label(
                    RichText::new("在客户端打开 Extendo，然后点击“连接”。")
                        .size(15.0)
                        .color(p.text),
                );
            }
            let many = status.viewers.len() > 1;
            for (n, v) in status.viewers.iter().enumerate() {
                if n > 0 {
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(10.0);
                }
                ui.horizontal(|ui| {
                    pill(ui, "已连接", p.good);
                    let via = if v.usb {
                        "USB 数据线".to_string()
                    } else {
                        format!("WiFi · {}", v.address)
                    };
                    ui.label(RichText::new(via).color(p.muted));
                    // 这一路看的是哪块屏：两路同时在线时，这是最容易看错的一栏。
                    if !v.screen_name.is_empty() {
                        ui.label(RichText::new(format!("· 看 {}", v.screen_name)).color(p.muted));
                    }
                    if many && v.has_keyboard {
                        ui.label(RichText::new("· 键盘归它").color(p.good));
                    }
                });
                ui.add_space(6.0);
                ui.label(RichText::new(&v.name).size(if many { 16.0 } else { 20.0 }).strong().color(p.text));
                if v.width > 0 {
                    ui.label(
                        RichText::new(format!("{} × {}", v.width, v.height)).color(p.muted),
                    );
                }
                if !v.codec.is_empty() {
                    ui.label(
                        RichText::new(format!("{} · {}", v.codec, v.encoder_name))
                            .size(13.0)
                            .color(p.muted),
                    );
                }
                ui.add_space(8.0);
                let mut hw_reason: Option<String> = None;
                ui.horizontal(|ui| {
                    let _ = stat(ui, p, &format!("{:.0}", v.fps), "帧/秒");
                    let _ = stat(ui, p, &format!("{:.1}", v.mbps), "Mbit/s");
                    let _ = stat(ui, p, &format!("{:.0} ms", v.encode_ms), "编码");
                    let hw = stat(ui, p, if v.hw { "硬件" } else { "软件" }, "编码方式");
                    if !v.hw {
                        let why = if v.hw_note.is_empty() {
                            "硬件编码器不可用，原因见日志".to_string()
                        } else {
                            v.hw_note.clone()
                        };
                        hw.on_hover_text(&why);
                        hw_reason = Some(why);
                    }
                });
                // Also spelled out under the tiles: a hover-only hint is
                // invisible on a screenshot, which is exactly when the
                // reason matters.
                if let Some(why) = hw_reason {
                    let short: String = why.chars().take(110).collect();
                    let short = if short.len() < why.len() {
                        format!("{short}…")
                    } else {
                        short
                    };
                    ui.label(RichText::new(short).size(11.0).color(p.warn))
                        .on_hover_text(&why);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("发送文件…").clicked() {
                        app.pick_and_send();
                    }
                    let reconnect = ui
                        .button("重新连接")
                        .on_hover_text("立即应用已更改的设置：客户端会自动连回来")
                        .clicked();
                    let disconnect = ui
                        .button("断开连接")
                        .on_hover_text("结束这一路串流，设备不会自动连回（要手动再点连接）")
                        .clicked();
                    if reconnect {
                        app.shared.command_to(Some(v.id), SessionCommand::Disconnect);
                    }
                    if disconnect {
                        app.shared.command_to(Some(v.id), SessionCommand::Kick);
                    }
                });
            }
        });
    }

    fn connect_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        if self.addresses_at.elapsed() > Duration::from_secs(10) {
            self.addresses = local_addresses();
            self.addresses_at = Instant::now();
        }
        let status = self.shared.status().clone();
        let settings = self.shared.settings();
        self.card(ui, "如何连接", |app, ui| {
            ui.columns(2, |cols| {
                let ui = &mut cols[0];
                ui.label(RichText::new("USB 数据线").strong().color(p.text));
                if !settings.usb {
                    ui.label(RichText::new("已在选项中关闭").color(p.muted));
                } else if status.adb_path.is_none() {
                    ui.label(RichText::new("未找到 adb").color(p.warn));
                    ui.label(
                        RichText::new("安装 Android platform-tools 后才能使用 USB。")
                            .size(12.0)
                            .color(p.muted),
                    );
                } else if status.usb_devices.is_empty() {
                    ui.label(
                        RichText::new("用 USB 连接客户端，并开启 USB 调试。").color(p.muted),
                    );
                } else {
                    for d in status.usb_devices.iter().filter(|d| !d.wifi) {
                        ui.label(RichText::new(d.model.as_str()).color(p.good));
                    }
                    ui.label(
                        RichText::new("在应用中点击“USB 数据线”。")
                            .size(12.0)
                            .color(p.muted),
                    );
                }

                let ui = &mut cols[1];
                ui.label(RichText::new("WiFi").strong().color(p.text));
                if !settings.wifi {
                    ui.label(RichText::new("已在选项中关闭").color(p.muted));
                } else if app.addresses.is_empty() {
                    ui.label(RichText::new("无网络连接").color(p.warn));
                } else {
                    for ip in &app.addresses {
                        let text = format!("{ip}:{}", settings.port);
                        if ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&text)
                                        .font(FontId::monospace(14.0))
                                        .color(p.accent),
                                )
                                .sense(egui::Sense::click()),
                            )
                            .on_hover_text("点击复制")
                            .clicked()
                        {
                            ui.ctx().copy_text(text);
                        }
                    }
                    ui.label(
                        RichText::new("需在同一网络；应用会自动找到本机。")
                            .size(12.0)
                            .color(p.muted),
                    );
                }
            });
        });
    }

    fn display_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let s = self.shared.settings();
        let connected = self.shared.status().viewer().is_some();
        self.card(ui, "显示", |app, ui| {
            egui::Grid::new("display")
                .num_columns(2)
                .spacing([18.0, 12.0])
                .show(ui, |ui| {
                    ui.label("模式");
                    ui.horizontal(|ui| {
                        for (mode, label) in [(Mode::Extend, "扩展"), (Mode::Mirror, "镜像")] {
                            if ui.selectable_label(s.mode == mode, label).clicked() {
                                app.update_setting(|s| s.mode = mode);
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("显示器");
                    let current = s.monitor.clone().unwrap_or_default();
                    let label = app
                        .monitors
                        .iter()
                        .find(|(v, _)| *v == current)
                        .map(|(_, l)| l.clone())
                        .unwrap_or_else(|| "自动".into());
                    egui::ComboBox::from_id_salt("monitor")
                        .selected_text(label)
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(s.monitor.is_none(), "自动")
                                .clicked()
                            {
                                app.update_setting(|s| s.monitor = None);
                            }
                            for (value, label) in app.monitors.clone() {
                                if ui
                                    .selectable_label(s.monitor.as_deref() == Some(&value), label)
                                    .clicked()
                                {
                                    app.update_setting(|s| s.monitor = Some(value.clone()));
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("缩放")
                        .on_hover_text("让客户端上的文字和窗口更大");
                    let scale_label = SCALES
                        .iter()
                        .find(|(v, _)| (*v - s.scale).abs() < 0.01)
                        .map(|(_, l)| *l)
                        .unwrap_or("自定义");
                    egui::ComboBox::from_id_salt("scale")
                        .selected_text(scale_label)
                        .show_ui(ui, |ui| {
                            for (v, l) in SCALES {
                                if ui.selectable_label((v - s.scale).abs() < 0.01, l).clicked() {
                                    app.update_setting(|s| s.scale = v);
                                }
                            }
                        });
                    ui.end_row();

                    ui.label("帧率")
                        .on_hover_text("只在客户端选「自动」时作为默认值；客户端自己选了帧率就以客户端为准");
                    ui.horizontal(|ui| {
                        for fps in [30, 60, 90, 120] {
                            if ui
                                .selectable_label(s.fps == fps, format!("{fps}"))
                                .clicked()
                            {
                                app.update_setting(|s| s.fps = fps);
                            }
                        }
                    });
                    ui.end_row();

                    ui.label("码率上限").on_hover_text(
                        "0 = 不限制，画面速率完全由客户端决定（推荐）。\
                         设一个数则是一道硬顶：客户端要得更多时会被截到这个值，\
                         适合用在带宽吃紧的 WiFi 上。",
                    );
                    let mut bitrate = s.bitrate_mbps;
                    let slider = egui::Slider::new(&mut bitrate, 0..=60)
                        .custom_formatter(|v, _| {
                            if v < 0.5 {
                                "不限".to_string()
                            } else {
                                format!("{v:.0} Mbit/s")
                            }
                        })
                        .custom_parser(|t| t.trim().parse::<f64>().ok());
                    if ui.add(slider).changed() {
                        app.update_setting(|s| s.bitrate_mbps = bitrate);
                    }
                    ui.end_row();
                });
            let installed = backend::virtual_display_installed();
            if backend::virtual_display_can_stay_on() {
                let mut manage = s.manage_virtual_display;
                if ui
                    .checkbox(
                        &mut manage,
                        "仅在客户端连接时启用虚拟显示器（推荐）",
                    )
                    .on_hover_text(
                        "关闭：虚拟显示器驱动会一直保持开启，可供其他用途使用。",
                    )
                    .changed()
                {
                    app.update_setting(|s| s.manage_virtual_display = manage);
                }
                if s.mode == Mode::Extend
                    && ui
                        .small_button("改用 Parsec 虚拟显示器驱动")
                        .on_hover_text(
                            "无需重启驱动即可添加和移除客户端屏幕。将下载 Parsec 签名的驱动，\
                             Windows 会请求管理员授权。",
                        )
                        .clicked()
                {
                    backend::install_virtual_display(s.tablet_size);
                }
            }
            if s.mode == Mode::Extend && installed == Some(true) {
                if let Some((w, h)) = backend::virtual_display_missing_size() {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "虚拟显示器尚不支持 {w}×{h}，客户端上会出现黑边。"
                            ))
                            .size(12.0)
                            .color(p.muted),
                        );
                        if ui
                            .small_button(format!("添加 {w}×{h}"))
                            .on_hover_text(
                                "Windows 会请求管理员授权。完成后请重新连接客户端。",
                            )
                            .clicked()
                        {
                            backend::install_virtual_display(Some((w, h)));
                        }
                    });
                }
            }
            if s.mode == Mode::Extend && installed == Some(false) {
                ui.add_space(6.0);
                Frame::default()
                    .fill(p.warn.gamma_multiply(0.12))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("在 Windows 上使用扩展模式需要虚拟显示器")
                                .strong()
                                .color(p.text),
                        );
                        ui.label(
                            RichText::new(
                                "Windows 自身无法新增屏幕，没有虚拟显示器时 Extendo 只能镜像。\
                                 只需安装一次 Parsec 的免费签名虚拟显示器驱动；之后 Extendo 会在\
                                 客户端连接时添加该屏幕，断开后移除，即使 Extendo 崩溃也能清理。",
                            )
                            .size(12.0)
                            .color(p.muted),
                        );
                        ui.add_space(4.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("设置扩展").color(Color32::WHITE),
                                )
                                .fill(p.accent),
                            )
                            .on_hover_text(
                                "将从 Parsec 下载虚拟显示器驱动 0.41。\
                                 Windows 会请求管理员授权。",
                            )
                            .clicked()
                        {
                            backend::install_virtual_display(s.tablet_size);
                        }
                    });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("更改将在下次连接时生效。")
                        .size(12.0)
                        .color(p.muted),
                );
                if connected && ui.small_button("立即应用").clicked() {
                    app.shared.command(SessionCommand::Disconnect);
                }
            });
        });
    }

    fn codec_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let connected = self.shared.status().viewer().is_some();
        self.card(ui, "编码器优先级", |app, ui| {
            ui.label(
                RichText::new(
                    "拖动排列，越靠上越优先；显卡或客户端不支持时会自动往下退。",
                )
                .size(12.0)
                .color(p.muted),
            );
            if std::env::var_os("SMON_CODEC").is_some() {
                ui.label(
                    RichText::new("注意：当前进程设了 SMON_CODEC，它会临时覆盖这里的顺序。")
                        .size(11.0)
                        .color(p.warn),
                );
            }
            ui.add_space(6.0);
            let mut order = app.shared.settings().codec_order;
            let mut changed = false;
            for i in 0..order.len() {
                let target = order[i];
                let (_zone, dropped) = ui.dnd_drop_zone::<CodecPref, _>(
                    Frame::default()
                        .fill(p.bg)
                        .stroke(Stroke::new(1.0, p.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 8)),
                    |ui| {
                        let drag = ui.dnd_drag_source(
                            egui::Id::new(("codec_order", i)),
                            target,
                            |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("拖动").size(11.0).color(p.muted));
                                    ui.label(RichText::new(target.label()).strong().color(p.text));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        // 展开式实心三角，比细线箭头更贴合这版 UI；
                                        // 中文字体里 ▲▼ 都有字形，不会显示成方框。
                                        if ui
                                            .small_button(RichText::new("▼").size(10.0))
                                            .clicked()
                                            && i + 1 < order.len()
                                        {
                                            order.swap(i, i + 1);
                                            changed = true;
                                        }
                                        if ui
                                            .small_button(RichText::new("▲").size(10.0))
                                            .clicked()
                                            && i > 0
                                        {
                                            order.swap(i - 1, i);
                                            changed = true;
                                        }
                                    });
                                });
                            },
                        );
                        drag.response.on_hover_cursor(egui::CursorIcon::Grab);
                    },
                );
                if let Some(dragged) = dropped {
                    if let Some(from) = order.iter().position(|c| *c == *dragged) {
                        if from != i {
                            let item = order.remove(from);
                            order.insert(i, item);
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                app.update_setting(|s| s.codec_order = order.clone());
                app.shared.changed();
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("更改将在下次连接时生效。")
                        .size(12.0)
                        .color(p.muted),
                );
                if connected && ui.small_button("立即应用").clicked() {
                    app.shared.command(SessionCommand::Disconnect);
                }
            });
        });
    }

    fn files_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let status = self.shared.status().clone();
        let settings = self.shared.settings();
        let connected = status.viewer().is_some();
        self.card(ui, "文件", |app, ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(connected, egui::Button::new("向客户端发送文件…"))
                    .clicked()
                {
                    app.pick_and_send();
                }
                ui.label(
                    RichText::new(if connected {
                        "也可将文件拖到此窗口"
                    } else {
                        "请先连接设备"
                    })
                    .size(12.0)
                    .color(p.muted),
                );
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("接收的文件：").color(p.muted));
                ui.label(
                    RichText::new(settings.save_dir.display().to_string())
                        .font(FontId::monospace(12.0)),
                );
            });
            ui.horizontal(|ui| {
                if ui.small_button("打开文件夹").clicked() {
                    let _ = std::fs::create_dir_all(&settings.save_dir);
                    crate::desktop::open_in_file_manager(&settings.save_dir.display().to_string());
                }
                if ui.small_button("更改…").clicked() {
                    let shared = app.shared.clone();
                    std::thread::spawn(move || {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            let mut s = shared.settings.lock().unwrap();
                            s.save_dir = dir;
                            s.save();
                            drop(s);
                            shared.changed();
                        }
                    });
                }
                if status
                    .transfers
                    .iter()
                    .any(|t| t.state != TransferState::Running)
                    && ui.small_button("清除已完成").clicked()
                {
                    app.shared.update_status(|s| {
                        s.transfers.retain(|t| t.state == TransferState::Running)
                    });
                }
            });
            if !status.transfers.is_empty() {
                ui.add_space(6.0);
            }
            for t in status.transfers.iter().rev().take(8) {
                ui.horizontal(|ui| {
                    // ↑↓ sit in every Chinese font; the emoji arrows do not.
                    let arrow = if t.incoming { "↓" } else { "↑" };
                    ui.label(RichText::new(arrow).color(p.accent));
                    ui.label(RichText::new(&t.name).color(p.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| match &t.state {
                        TransferState::Running => {
                            let frac = if t.size > 0 {
                                t.done as f32 / t.size as f32
                            } else {
                                0.0
                            };
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(140.0)
                                    .show_percentage(),
                            );
                        }
                        TransferState::Done => {
                            if t.incoming {
                                if let Some(path) = &t.path {
                                    if ui.small_button("打开").clicked() {
                                        crate::desktop::open_file(path);
                                    }
                                }
                            }
                            ui.label(
                                RichText::new(human_size(t.size)).color(p.good),
                            );
                        }
                        TransferState::Failed(e) => {
                            ui.label(RichText::new(format!("失败：{e}")).color(p.bad));
                        }
                    });
                });
            }
        });
    }

    fn options_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let s = self.shared.settings();
        self.card(ui, "选项", |app, ui| {
            // Login startup first: it is the switch people come here for, and
            // it has to point at wherever this copy of the exe lives.
            let mut at_login = crate::background::start_at_login();
            if ui
                .checkbox(
                    &mut at_login,
                    "开机自动静默运行（不弹窗口，托盘待命）",
                )
                .changed()
            {
                match crate::background::set_start_at_login(at_login) {
                    Ok(()) => {
                        app.login_error = None;
                        if at_login {
                            // Behaves like a background service, so closing
                            // the window must not stop it either.
                            app.update_setting(|s| s.run_in_background = true);
                            log::info!("Extendo will start silently when you log in");
                        } else {
                            log::info!("Extendo won't start when you log in");
                        }
                    }
                    Err(e) => {
                        app.login_error = Some(format!("{e:#}"));
                        log::error!("{e:#}");
                    }
                }
            }
            if let Some(e) = &app.login_error {
                ui.label(RichText::new(e).size(12.0).color(p.bad));
            } else if at_login {
                if let Ok(cmd) = crate::background::autostart_command() {
                    ui.label(
                        RichText::new(format!("登录后自动运行：{cmd}"))
                            .size(11.0)
                            .color(p.muted),
                    );
                }
            }
            let mut background = s.run_in_background;
            if ui
                .checkbox(
                    &mut background,
                    "关闭窗口后继续在后台运行",
                )
                .changed()
            {
                app.update_setting(|s| s.run_in_background = background);
            }
            let mut clipboard = s.clipboard;
            if ui
                .checkbox(&mut clipboard, "与客户端同步剪贴板")
                .on_hover_text(
                    "默认关闭。打开后两端剪贴板互通：电脑上复制，客户端上粘贴（反之亦然）。",
                )
                .changed()
            {
                app.update_setting(|s| s.clipboard = clipboard);
            }
            let mut usb = s.usb;
            if ui
                .checkbox(&mut usb, "允许 USB 连接（adb）")
                .changed()
            {
                app.update_setting(|s| s.usb = usb);
            }
            let mut wifi = s.wifi;
            if ui
                .checkbox(
                    &mut wifi,
                    "允许 WiFi 连接（关闭后仅 USB，端口关闭）",
                )
                .changed()
            {
                app.update_setting(|s| s.wifi = wifi);
            }
            ui.horizontal(|ui| {
                ui.label("端口");
                let mut port = s.port;
                if ui
                    .add(egui::DragValue::new(&mut port).range(1024..=65535))
                    .changed()
                {
                    app.update_setting(|s| s.port = port);
                }
                ui.label(RichText::new("重启后生效").size(12.0).color(p.muted));
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(2.0);
            // 「客户端连上时自动启动」（v0.7.0）。
            ui.label(
                RichText::new("客户端连上时自动启动")
                    .strong()
                    .color(p.text),
            );
            ui.label(
                RichText::new("客户端连上时按顺序打开；已在运行的 exe 不会重复启动。")
                    .size(12.0)
                    .color(p.muted),
            );
            let mut items = s.autostart.clone();
            let mut items_changed = false;
            let mut remove: Option<usize> = None;
            for (i, item) in items.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    let mut silent = item.silent;
                    if ui
                        .checkbox(&mut silent, "静默")
                        .on_hover_text("隐藏控制台黑框（对 .exe 与 .bat/.cmd 生效）")
                        .changed()
                    {
                        item.silent = silent;
                        items_changed = true;
                    }
                    let disp = std::path::Path::new(&item.path)
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_else(|| item.path.clone());
                    ui.label(RichText::new(&disp).color(p.text))
                        .on_hover_text(&item.path);
                    if ui.small_button("移除").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                items.remove(i);
                items_changed = true;
            }
            if ui.button("添加文件…").clicked() {
                if let Some(path) = rfd::FileDialog::new().pick_file() {
                    items.push(crate::state::AutostartItem {
                        path: path.display().to_string(),
                        silent: true,
                    });
                    items_changed = true;
                }
            }
            if items_changed {
                app.update_setting(|s2| s2.autostart = items.clone());
            }
            ui.horizontal(|ui| {
                let mut close = s.autostart_close;
                if ui
                    .checkbox(&mut close, "客户端全部断开后自动关闭上述程序")
                    .on_hover_text("只关闭由本功能拉起的进程；你事先自己开着的不受影响。\
                                    关闭前会先确认程序没有正在使用的网络连接，\
                                    有人还在用（比如笔记本正连着 Sunshine）就继续等。")
                    .changed()
                {
                    app.update_setting(|s| s.autostart_close = close);
                }
                if close {
                    let mut mins = s.autostart_close_min;
                    if ui
                        .add(
                            egui::DragValue::new(&mut mins)
                                .range(0.0..=120.0)
                                .speed(0.1)
                                .suffix(" 分钟后关闭"),
                        )
                        .on_hover_text("0 = 立即关闭。为防切换设备的瞬间误判，实际至少等 3 秒。")
                        .changed()
                    {
                        app.update_setting(|s| s.autostart_close_min = mins);
                    }
                }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        "可稍后点击托盘图标或重新启动 Extendo 打开窗口。",
                    )
                    .size(12.0)
                    .color(p.muted),
                );
                if ui.button("退出 Extendo").clicked() {
                    crate::background::send(crate::background::Request::Quit);
                }
            });
        });
    }

    fn tabs(&mut self, ui: &mut Ui) {
        let p = self.palette();
        Frame::default()
            .fill(p.card)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.columns(4, |cols| {
                    for (col, (tab, label)) in cols.iter_mut().zip([
                        (Tab::Screen, "屏幕"),
                        (Tab::Mirror, "镜像"),
                        (Tab::Storage, "存储"),
                        (Tab::Shortcuts, "按键"),
                    ]) {
                        let selected = self.tab == tab;
                        let text = RichText::new(label).size(13.5).color(if selected {
                            Color32::WHITE
                        } else {
                            p.muted
                        });
                        let button = egui::Button::new(text)
                            .fill(if selected {
                                p.accent
                            } else {
                                Color32::TRANSPARENT
                            })
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(9))
                            .min_size(Vec2::new(col.available_width(), 34.0));
                        if col.add(button).clicked() {
                            self.tab = tab;
                        }
                    }
                });
            });
        ui.add_space(12.0);
    }

    fn mirror_devices_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let status = self.shared.status().clone();
        self.card(ui, "手机镜像", |app, ui| {
            ui.label(
                RichText::new("在本机上查看并控制手机，并同步声音。支持数据线或 WiFi。")
                    .color(p.text),
            );
            ui.add_space(6.0);
            let Some((_, version)) = &status.scrcpy else {
                ui.label(RichText::new("未找到镜像引擎。").color(p.warn).strong());
                let hint = if cfg!(windows) {
                    "extendo.exe 旁边缺少镜像引擎，请重新安装 Extendo。"
                } else {
                    "缺少镜像引擎，请重新安装 Extendo。"
                };
                ui.label(RichText::new(hint).color(p.muted));
                return;
            };
            if status.adb_path.is_none() {
                ui.label(RichText::new("未找到 adb：请安装 Android platform-tools。").color(p.warn));
                return;
            }
            // Screenshot hook (`SMON_FAKE_MIRROR=1`): draws a running phone so
            // the per-device buttons can be looked at without hardware.
            let fake = std::env::var_os("SMON_FAKE_MIRROR").is_some();
            let mut devices = status.usb_devices.clone();
            if devices.is_empty() && fake {
                devices.push(AdbDevice {
                    serial: "FAKE0001".to_string(),
                    model: "Pixel 7".to_string(),
                    wifi: false,
                    wifi_debugging: false,
                });
            }
            if devices.is_empty() {
                ui.label(
                    RichText::new("未找到手机。请开启 USB 调试后插入，或在下方通过 WiFi 连接。")
                        .color(p.muted),
                );
            }
            for d in &devices {
                let running = fake || status.mirroring.contains(&d.serial);
                let busy = status.mirror_busy.iter().find(|(s, _)| *s == d.serial).map(|(_, m)| m.clone());
                Frame::default()
                    .fill(p.bg)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            // A colored dot stands in for the cable/wifi emoji, which
                            // no bundled font can draw.
                            let dot_color = if d.wifi { p.accent } else { p.muted };
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                            ui.vertical(|ui| {
                                ui.label(RichText::new(&d.model).strong().color(p.text));
                                let how = if d.wifi { format!("WiFi · {}", d.serial) } else { "USB 数据线".into() };
                                ui.label(RichText::new(how).size(12.0).color(p.muted));
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                // These all sit on one line beside the device
                                // name, and the default window is only 580 px
                                // wide — tighter gaps keep them off the name.
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.spacing_mut().button_padding.x = 9.0;
                                if running {
                                    if ui.button("停止").clicked() {
                                        mirror::stop(&d.serial);
                                    }
                                    for (shape, tip, action) in [
                                        (NavIcon::Recents, "最近任务", mirror::PhoneAction::Recents),
                                        (NavIcon::Home, "主页", mirror::PhoneAction::Home),
                                        (NavIcon::Back, "返回", mirror::PhoneAction::Back),
                                    ] {
                                        if nav_button(ui, p, shape, tip) {
                                            mirror::phone_action(app.shared.clone(), d.serial.clone(), action);
                                        }
                                    }
                                    ui.menu_button("更多", |ui| {
                                        use mirror::PhoneAction as A;
                                        for (label, action) in [
                                            ("音量加", A::VolumeUp),
                                            ("音量减", A::VolumeDown),
                                            ("电源（锁屏 / 唤醒）", A::Power),
                                            ("打开通知", A::Notifications),
                                            ("截图到 下载/Extendo", A::Screenshot),
                                        ] {
                                            if ui.button(label).clicked() {
                                                mirror::phone_action(app.shared.clone(), d.serial.clone(), action);
                                                ui.close();
                                            }
                                        }
                                    });
                                    ui.label(RichText::new("镜像中").color(p.good));
                                } else if ui
                                    .add(egui::Button::new(RichText::new("镜像").color(Color32::WHITE)).fill(p.accent))
                                    .clicked()
                                {
                                    mirror::start(app.shared.clone(), d.clone());
                                }
                                if d.wifi_debugging
                                    && ui
                                        .small_button("关闭 WiFi")
                                        .on_hover_text(
                                            "关闭手机在网络上的调试端口（5555）。\
                                             之后镜像需要重新插线。",
                                        )
                                        .clicked()
                                {
                                    mirror::disable_wifi(app.shared.clone(), d.clone());
                                }
                                if d.wifi {
                                    if ui.small_button("忘记").on_hover_text("断开并移除").clicked() {
                                        mirror::disconnect(app.shared.clone(), d.serial.clone(), true);
                                    }
                                } else if let Some(msg) = &busy {
                                    ui.spinner();
                                    ui.label(RichText::new(msg).size(12.0).color(p.muted));
                                } else if !d.wifi_debugging
                                    && ui
                                    .small_button("使用 WiFi")
                                    .on_hover_text("将该手机切换到 WiFi，即可拔掉数据线")
                                    .clicked()
                                {
                                    mirror::enable_wifi(app.shared.clone(), d.clone());
                                }
                            });
                        });
                    });
                ui.add_space(6.0);
            }
            ui.add_space(4.0);
            // Wireless debugging services found over mDNS. Known phones are
            // reconnected automatically; new ones can be added with one click
            // without typing Android's rotating port.
            let connected: std::collections::HashSet<&str> =
                devices.iter().map(|d| d.serial.as_str()).collect();
            let discovered: Vec<_> = status
                .mdns_services
                .iter()
                .filter(|s| !connected.contains(s.address.as_str()))
                .collect();
            if !discovered.is_empty() {
                ui.label(
                    RichText::new("发现无线调试手机（连接一次后，端口再变会自动重连）")
                        .size(12.0)
                        .color(p.muted),
                );
                for svc in discovered {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · {}",
                                mirror::phone_model(&svc.name),
                                svc.address
                            ))
                            .size(12.0)
                            .color(p.text),
                        );
                        if ui.small_button("连接").clicked() {
                            mirror::connect_mdns(app.shared.clone(), (*svc).clone());
                        }
                    });
                }
            }
            if let Some(note) = &status.mdns_note {
                ui.label(RichText::new(note).size(12.0).color(p.warn));
            }
            if let Some((ok, note)) = &status.connect_note {
                ui.label(
                    RichText::new(note)
                        .size(12.0)
                        .color(if *ok { p.good } else { p.warn }),
                );
            }
            if let Some(pairing) = &status.mdns_pairing {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("手机已打开「使用配对码配对设备」，配对一次即可长期免配对")
                        .size(12.0)
                        .color(p.text),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut app.mirror_pair_code)
                            .hint_text("6 位配对码")
                            .desired_width(100.0),
                    );
                    if ui.button("配对").clicked() {
                        mirror::pair(
                            app.shared.clone(),
                            pairing.address.clone(),
                            app.mirror_pair_code.clone(),
                        );
                    }
                    ui.label(RichText::new(&pairing.address).size(12.0).color(p.muted));
                });
            }
            if let Some((ok, note)) = &status.pair_note {
                ui.label(
                    RichText::new(note)
                        .size(12.0)
                        .color(if *ok { p.good } else { p.warn }),
                );
            }
            ui.horizontal(|ui| {
                ui.label("按地址连接");
                ui.add(egui::TextEdit::singleline(&mut app.mirror_address).hint_text("192.168.1.50").desired_width(160.0));
                if ui.button("连接").clicked() && !app.mirror_address.trim().is_empty() {
                    mirror::connect(app.shared.clone(), app.mirror_address.trim().to_string());
                }
            });
            ui.label(
                RichText::new(format!(
                    "WiFi：手机开启无线调试后会自动发现当前端口并连接已配对手机，不用再手输端口；也可先插数据线点“使用 WiFi”。· 由 {version} 提供支持"
                ))
                .size(12.0)
                .color(p.muted),
            );
            if status.viewer().is_some_and(|v| v.usb) && !status.mirroring.is_empty() {
                ui.label(
                    RichText::new("提示：不要镜像正在显示本机画面的客户端，否则画面会无限递归。")
                        .size(12.0)
                        .color(p.warn),
                );
            }
        });
    }

    fn mirror_options_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let m = self.shared.settings().mirror;
        self.card(ui, "镜像选项", |app, ui| {
            let mut next = m.clone();
            egui::Grid::new("mirror_opts")
                .num_columns(2)
                .spacing([18.0, 12.0])
                .show(ui, |ui| {
                    ui.label("分辨率");
                    let label = match next.max_size {
                        0 => "完整".to_string(),
                        n => format!("{n} px"),
                    };
                    egui::ComboBox::from_id_salt("mirror_size")
                        .selected_text(label)
                        .show_ui(ui, |ui| {
                            for (v, l) in [
                                (0, "完整"),
                                (1920, "1920 px"),
                                (1600, "1600 px"),
                                (1280, "1280 px"),
                                (1024, "1024 px"),
                                (800, "800 px"),
                            ] {
                                ui.selectable_value(&mut next.max_size, v, l);
                            }
                        });
                    ui.end_row();

                    ui.label("帧率");
                    ui.horizontal(|ui| {
                        for f in [30, 60, 90, 120] {
                            ui.selectable_value(&mut next.max_fps, f, format!("{f}"));
                        }
                    });
                    ui.end_row();

                    ui.label("码率");
                    ui.add(egui::Slider::new(&mut next.bitrate_mbps, 2..=32).suffix(" Mbit/s"));
                    ui.end_row();
                });
            ui.add_space(6.0);
            ui.checkbox(
                &mut next.navbar,
                "在镜像窗口底部显示导航栏（返回 · 主页 · 最近任务）",
            );
            ui.checkbox(
                &mut next.screen_off,
                "镜像时关闭手机屏幕（省电；随时可按 Alt+O 恢复）",
            );
            ui.checkbox(
                &mut next.audio,
                "在本机播放手机声音（Android 11+）",
            );
            ui.checkbox(
                &mut next.stay_awake,
                "连接时保持手机唤醒",
            );
            ui.checkbox(
                &mut next.physical_keyboard,
                "模拟物理键盘（游戏、键盘布局）",
            );
            ui.checkbox(&mut next.show_touches, "在手机上显示触摸点");
            ui.checkbox(&mut next.always_on_top, "镜像窗口始终置顶");
            ui.checkbox(&mut next.fullscreen, "以全屏启动");
            ui.checkbox(
                &mut next.power_off_on_close,
                "关闭窗口时锁定手机",
            );
            ui.checkbox(
                &mut next.record,
                "录制视频到 下载/Extendo/Recordings",
            );
            ui.checkbox(
                &mut next.camera,
                "显示手机摄像头画面而非屏幕（Android 12+）",
            );
            ui.checkbox(
                &mut next.mdns_auto,
                "自动发现无线调试端口（mDNS，端口变化后自动重连）",
            );
            ui.label(
                RichText::new("更改将在下次打开镜像窗口时生效。")
                    .size(12.0)
                    .color(p.muted),
            );
            if next != m {
                app.update_setting(|s| s.mirror = next);
            }
        });
    }

    fn storage_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let status = self.shared.status().clone();
        if self.storage_address.is_empty() {
            self.storage_address = self.shared.settings().storage_address;
        }
        self.card(ui, "手机存储", |app, ui| {
            ui.label(RichText::new("像使用 U 盘一样，在本机上浏览和复制手机文件。").color(p.text));
            ui.add_space(4.0);
            ui.label(
                RichText::new("1. 在手机上打开 Extendo，进入“手机存储”，然后点击“开始”。\n2. 在此处打开。提示登录时，用手机显示的密码以“extendo”身份登录。")
                    .color(p.muted),
            );
            ui.add_space(10.0);

            ui.label(RichText::new("通过 USB 数据线").strong().color(p.text));
            let usb: Vec<AdbDevice> = status.usb_devices.iter().filter(|d| !d.wifi).cloned().collect();
            if usb.is_empty() {
                ui.label(RichText::new("没有已开启 USB 调试并插入的手机。").size(12.0).color(p.muted));
            }
            for d in usb {
                ui.horizontal(|ui| {
                    ui.label(&d.model);
                    if ui.button("打开文件").clicked() {
                        storage::open_usb(app.shared.clone(), d.serial.clone());
                    }
                });
            }
            ui.add_space(10.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("通过 WiFi").strong().color(p.text));
                if status.storage_searching {
                    ui.spinner();
                } else if ui.small_button("查找手机").clicked() {
                    storage::search(app.shared.clone());
                }
            });
            for ph in &status.storage_phones {
                ui.horizontal(|ui| {
                    ui.label(format!("{}  ·  {}", ph.name, ph.address));
                    if ui.button("打开文件").clicked() {
                        storage::open(&format!("{}:{}", ph.address, ph.port));
                    }
                });
            }
            ui.horizontal(|ui| {
                ui.label("地址");
                ui.add(egui::TextEdit::singleline(&mut app.storage_address).hint_text("192.168.1.50").desired_width(160.0));
                if ui.button("打开").clicked() && !app.storage_address.trim().is_empty() {
                    let address = app.storage_address.trim().to_string();
                    app.update_setting(|s| s.storage_address = address.clone());
                    storage::open(&address);
                }
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new("将在文件管理器中打开手机（ftp://）。请仅在可信网络中使用。")
                    .size(12.0)
                    .color(p.muted),
            );
        });
    }

    fn shortcuts_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        self.card(ui, "手机镜像快捷键", |_, ui| {
            ui.label(RichText::new("在镜像窗口中使用。Alt 可替换为 Super（Windows）键。").color(p.muted));
            ui.add_space(6.0);
            shortcut_grid(ui, p, mirror::SHORTCUTS);
        });
        self.card(ui, "客户端手势", |_, ui| {
            shortcut_grid(
                ui,
                p,
                &[
                    (
                        "边缘手柄",
                        "打开工具栏：键盘、Ctrl/Alt/Shift/Super、复制、粘贴、文件",
                    ),
                    (
                        "触摸屏模式",
                        "直接触摸 PC；GNOME 下支持双指缩放与滑动",
                    ),
                    ("触控板 · 轻点", "单击"),
                    ("触控板 · 双指轻点", "右键"),
                    ("触控板 · 三指轻点", "中键"),
                    ("触控板 · 双指", "滚动"),
                    ("触控板 · 长按", "拖拽"),
                    (
                        "手写笔或鼠标",
                        "直接定位；笔上按钮 = 右键",
                    ),
                    ("客户端上的键盘", "在 PC 上输入"),
                ],
            );
        });
        self.card(ui, "本窗口", |_, ui| {
            shortcut_grid(
                ui,
                p,
                &[
                    (
                        "将文件拖到窗口上",
                        "发送到已连接的客户端",
                    ),
                    ("点击 WiFi 地址", "复制该地址"),
                ],
            );
        });
    }

    fn security_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let status = self.shared.status().clone();
        let settings = self.shared.settings();
        self.card(ui, "安全", |app, ui| {
            ui.horizontal(|ui| {
                pill(ui, "已加密", p.good);
                ui.label(RichText::new("所有连接均使用 TLS 加密。").color(p.muted));
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("本机配对码：").color(p.text));
                ui.label(
                    RichText::new(&status.pairing_code)
                        .font(FontId::monospace(18.0))
                        .strong()
                        .color(p.accent),
                );
            });
            ui.label(
                RichText::new(
                    "新的 WiFi 客户端需先在此处允许，且客户端上应显示相同的配对码。\
                     若配对码不一致，可能存在中间人攻击：请拒绝。",
                )
                .size(12.0)
                .color(p.muted),
            );
            ui.add_space(8.0);
            ui.label(RichText::new("受信任的客户端").strong().color(p.text));
            if settings.trusted_devices.is_empty() {
                ui.label(
                    RichText::new("暂无。USB 连接始终被允许。")
                        .size(12.0)
                        .color(p.muted),
                );
            }
            for d in &settings.trusted_devices {
                ui.horizontal(|ui| {
                    ui.label(d.name.as_str());
                    if ui.small_button("移除").clicked() {
                        let id = d.id.clone();
                        app.update_setting(|s| s.trusted_devices.retain(|t| t.id != id));
                    }
                });
            }
            ui.add_space(6.0);
            let mut usb_only = !settings.wifi;
            if ui
                .checkbox(
                    &mut usb_only,
                    "仅 USB：关闭网络端口（WiFi 客户端将无法连接）",
                )
                .changed()
            {
                app.update_setting(|s| s.wifi = !usb_only);
            }
        });
    }

    /// Asks whether a new WiFi tablet may connect.
    fn pairing_dialog(&mut self, ctx: &egui::Context) {
        let p = self.palette();
        let status = self.shared.status().clone();
        let Some(req) = status.pairing else {
            self.pairing_seen = None;
            return;
        };
        if self.pairing_seen.as_deref() != Some(&req.id) {
            self.pairing_seen = Some(req.id.clone());
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                egui::UserAttentionType::Critical,
            ));
        }
        egui::Modal::new(egui::Id::new("pairing")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.label(
                RichText::new("允许此客户端连接？")
                    .size(20.0)
                    .strong()
                    .color(p.text),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(req.name.as_str())
                    .size(16.0)
                    .color(p.text),
            );
            ui.label(RichText::new(format!("来自 {}，通过 WiFi", req.address)).color(p.muted));
            ui.add_space(10.0);
            ui.label(RichText::new("请确认客户端显示以下配对码：").color(p.text));
            ui.label(
                RichText::new(&status.pairing_code)
                    .font(FontId::monospace(30.0))
                    .strong()
                    .color(p.accent),
            );
            ui.label(
                RichText::new("若不一致，请选择“拒绝”。")
                    .size(12.0)
                    .color(p.muted),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("拒绝").clicked() {
                    self.shared.answer_pairing(PairingDecision::Deny);
                }
                if ui.button("允许一次").clicked() {
                    self.shared.answer_pairing(PairingDecision::AllowOnce);
                }
                if ui
                    .add(
                        egui::Button::new(RichText::new("始终允许").color(Color32::WHITE))
                            .fill(p.accent),
                    )
                    .clicked()
                {
                    self.shared.answer_pairing(PairingDecision::AlwaysAllow);
                }
            });
        });
    }

    fn footer(&mut self, ui: &mut Ui) {
        let p = self.palette();
        ui.add_space(16.0);
        egui::CollapsingHeader::new(RichText::new("关于").color(p.muted))
            .default_open(false)
            .show(ui, |ui| {
                ui.label(RichText::new(format!("Extendo {}", env!("CARGO_PKG_VERSION"))).color(p.text));
                ui.label(RichText::new("开发者：Md. Hafijur Rahman").color(p.muted));
                ui.horizontal(|ui| {
                    ui.label(RichText::new("GitHub：").color(p.muted));
                    ui.hyperlink_to(
                        "hanlin1987/extendo-zh",
                        "https://github.com/hanlin1987/extendo-zh",
                    );
                });
                ui.label(RichText::new("许可证：MIT").color(p.muted));
                ui.label(
                    RichText::new(
                        "第三方软件：scrcpy（Apache-2.0）、OpenH264（BSD-2-Clause）、egui、rustls \
                         及其他 Rust 库（MIT/Apache-2.0），Windows 上使用 Parsec 虚拟显示器驱动。\
                         详见 GitHub 仓库中的 THIRD_PARTY_NOTICES.md。",
                    )
                    .size(12.0)
                    .color(p.muted),
                );
                ui.label(
                    RichText::new(
                        "本应用由 AI 生成，可能无法提供开发者支持。",
                    )
                    .size(12.0)
                    .color(p.muted),
                );
            });
        ui.add_space(8.0);
    }

    fn log_card(&mut self, ui: &mut Ui) {
        let p = self.palette();
        let lines: Vec<String> = self.shared.log.lock().unwrap().iter().cloned().collect();
        egui::CollapsingHeader::new(RichText::new("活动日志").color(p.muted))
            .default_open(false)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in lines {
                            ui.label(
                                RichText::new(line)
                                    .font(FontId::monospace(11.5))
                                    .color(p.muted),
                            );
                        }
                    });
            });
    }

    fn pick_and_send(&self) {
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("向客户端发送文件")
                .pick_files()
            {
                shared.command(SessionCommand::SendFiles(paths));
            }
        });
    }

    fn handle_dropped_files(&self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() && !self.shared.command(SessionCommand::SendFiles(dropped)) {
            log::warn!("connect a device before sending files");
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        crate::background::set_window(None);
        // 退出程序时观看端可能还按着某个键（Shift/Ctrl/鼠标键）。会话线程
        // 是游离的，进程一走就没机会补 keyup，主机会一直以为键被按住，
        // 只剩重启能恢复。退出前统一松开（v0.8.7）。
        self.shared.release_all_input();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // 点叉 = 收进托盘（v0.5.7）。注销窗口会毁掉唯一的事件循环，托盘再也
        // 叫不回来；隐藏起来之后，托盘点击用 ShowWindow 把同一个窗口亮出来。
        if ctx.input(|i| i.viewport().close_requested())
            && self.shared.settings().run_in_background
            && !crate::background::quit_requested()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden_to_tray = true;
        }
        for request in crate::background::take() {
            match request {
                crate::background::Request::Show => {
                    self.hidden_to_tray = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                crate::background::Request::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close)
                }
            }
        }
        self.apply_theme(&ctx);
        self.handle_dropped_files(&ctx);
        let p = self.palette();
        egui::CentralPanel::default()
            .frame(Frame::default().fill(p.bg).inner_margin(Margin::same(20)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.header(ui);
                        self.tabs(ui);
                        match self.tab {
                            Tab::Screen => {
                                self.status_card(ui);
                                self.connect_card(ui);
                                self.display_card(ui);
                                self.codec_card(ui);
                                self.files_card(ui);
                                self.security_card(ui);
                                self.options_card(ui);
                            }
                            Tab::Mirror => {
                                self.mirror_devices_card(ui);
                                self.mirror_options_card(ui);
                            }
                            Tab::Storage => self.storage_card(ui),
                            Tab::Shortcuts => self.shortcuts_card(ui),
                        }
                        self.log_card(ui);
                        self.footer(ui);
                    });
            });
        self.pairing_dialog(&ctx);
        // Refresh stats even when no other event arrives.
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

/// The three Android navigation keys.
#[derive(Clone, Copy)]
enum NavIcon {
    Recents,
    Home,
    Back,
}

/// A navigation key, drawn instead of typed.
///
/// v0.5.4 spelled these as "□" "○" "◁" and the fonts that arrive with Extendo
/// have no glyph for two of the three, so the user saw empty boxes. Shapes are
/// drawn here so they look the same on every machine.
fn nav_button(ui: &mut Ui, p: &Palette, icon: NavIcon, tip: &str) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(28.0, 26.0), egui::Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(8),
        if hovered { p.card } else { p.bg },
        Stroke::new(1.0, if hovered { p.accent } else { p.border }),
        egui::StrokeKind::Inside,
    );
    let center = rect.center();
    let stroke = Stroke::new(1.6, if hovered { p.accent } else { p.text });
    match icon {
        NavIcon::Recents => {
            painter.rect_stroke(
                egui::Rect::from_center_size(center, Vec2::splat(10.0)),
                CornerRadius::same(2),
                stroke,
                egui::StrokeKind::Middle,
            );
        }
        NavIcon::Home => {
            painter.circle_stroke(center, 5.5, stroke);
        }
        NavIcon::Back => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    center + Vec2::new(-5.0, 0.0),
                    center + Vec2::new(4.5, -6.0),
                    center + Vec2::new(4.5, 6.0),
                ],
                Color32::TRANSPARENT,
                stroke,
            ));
        }
    }
    response.on_hover_text(tip).clicked()
}

fn pill(ui: &mut Ui, text: &str, color: Color32) {
    Frame::default()
        .fill(color.gamma_multiply(0.15))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).strong().size(13.0));
        });
}

fn stat(ui: &mut Ui, p: &Palette, value: &str, label: &str) -> egui::Response {
    Frame::default()
        .fill(p.bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 8))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(value).size(18.0).strong().color(p.text));
                ui.label(RichText::new(label).size(11.0).color(p.muted));
            });
        })
        .response
}

fn shortcut_grid(ui: &mut Ui, p: &Palette, rows: &[(&str, &str)]) {
    // Keys column scales with the window; descriptions wrap.
    let key_width = (ui.available_width() * 0.42).clamp(120.0, 240.0);
    for (i, (keys, what)) in rows.iter().enumerate() {
        let fill = if i % 2 == 0 {
            p.bg
        } else {
            Color32::TRANSPARENT
        };
        Frame::default()
            .fill(fill)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [key_width, 18.0],
                        egui::Label::new(
                            RichText::new(*keys)
                                .font(FontId::monospace(13.0))
                                .color(p.accent),
                        )
                        .wrap(),
                    );
                    ui.add(egui::Label::new(RichText::new(*what).color(p.text)).wrap());
                });
            });
    }
}

fn load_logo(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let icon =
        eframe::icon_data::from_png_bytes(include_bytes!("../../assets/extendo-256.png")).ok()?;
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    Some(ctx.load_texture("logo", image, egui::TextureOptions::LINEAR))
}

fn monitor_choices() -> Vec<(String, String)> {
    let list = backend::list_monitors().unwrap_or_default();
    list.into_iter()
        .map(|m| {
            // Windows entries look like "0: \\.\DISPLAY1 1920x1080 ..."; the
            // setting stores the index. Linux entries are connector names.
            match m.split_once(':') {
                Some((idx, rest)) if idx.chars().all(|c| c.is_ascii_digit()) => {
                    (idx.to_string(), rest.trim().to_string())
                }
                _ => (m.clone(), m),
            }
        })
        .collect()
}

fn local_addresses() -> Vec<IpAddr> {
    let mut ips: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        // Container and VM bridges aren't reachable from the tablet.
        .filter(|i| {
            ![
                "docker", "br-", "veth", "virbr", "vmnet", "vboxnet", "tun", "tap", "wg",
            ]
            .iter()
            .any(|p| i.name.starts_with(p))
        })
        .map(|i| i.ip())
        .filter(|ip| ip.is_ipv4())
        .collect();
    ips.sort();
    ips.dedup();
    ips
}
