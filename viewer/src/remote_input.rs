//! 客户端 → 主机的键鼠转发（v0.6.1）。
//!
//! v0.4.0 起 PC 客户端是「只看不控」的：egui 的指针和键盘事件一个都不往主机发，
//! 于是拿它当笔记本副屏时只能看、动不了。0.6.0 加双屏时也没有一起补上。这个模块
//! 把整条链路接回去，规则和安卓端保持一致：
//!
//! * 指针位置按**画面的矩形**（`cursor::fit_rect` 算出来的那条，不是整个窗口）
//!   归一化。有黑边时映射仍然正确，和主机端 `move_to` 的算法一一对应。
//! * 按键发 X11 keysym，特殊键用经典值（0xff08 之类），可打印字符用码点
//!   （Latin-1 直接用，其余 `0x0100_0000 + cp`）。主机端 `keysym_to_vk`
//!   按这套表翻译成虚拟键码，翻译不了的走 Unicode 注入。
//! * **可打印字符只走 `Event::Text`**，字母/数字键不重复发 keysym，否则一个字
//!   会打两遍（VK 一次 + Unicode 一次）。只有按住 Ctrl/Alt 时才改用 keysym，
//!   这样 Ctrl+C、Alt+Tab 这类组合键才到得了主机。
//! * Ctrl+Alt+Shift+Q 不转发：它是本地的「断开连接」组合键（Moonlight 风格），
//!   转发会连主机上的程序一起关掉。
//! * 所有发出去的键都记在 `sent` 里，松开时按账本补 keyup。只靠事件自带的
//!   修饰键状态是不够的：先松 Ctrl 再松 C，松开事件里 `ctrl` 已经是 false，
//!   于是 C 永远留在按下状态（v0.8.0 的卡键 bug）。
//! * 「捕获系统键盘快捷键」关掉时，Alt / Win 参与的组合整组放行给 Windows；
//!   打开时由 `keyhook` 在系统层把它们吞下来再从这里补发，否则本地和主机
//!   会各响应一次。
//!
//! 只在窗口有焦点时发送。失焦、切换会话、断开时把所有按下的键（含键盘）
//! 松开，免得主机那边卡住一个按住不放的左键或者 Alt。

use std::collections::HashSet;

use crate::net::Session;
use crate::protocol::{MouseButton, MouseEvent};
use egui::{Key, PointerButton, Response};

/// X11 keysym，与 `android/.../Keysyms.kt` 同一套值。
mod ks {
    pub const BACKSPACE: u32 = 0xff08;
    pub const TAB: u32 = 0xff09;
    pub const RETURN: u32 = 0xff0d;
    pub const ESCAPE: u32 = 0xff1b;
    pub const DELETE: u32 = 0xffff;
    pub const HOME: u32 = 0xff50;
    pub const LEFT: u32 = 0xff51;
    pub const UP: u32 = 0xff52;
    pub const RIGHT: u32 = 0xff53;
    pub const DOWN: u32 = 0xff54;
    pub const PAGE_UP: u32 = 0xff55;
    pub const PAGE_DOWN: u32 = 0xff56;
    pub const END: u32 = 0xff57;
    pub const INSERT: u32 = 0xff63;
    pub const SHIFT: u32 = 0xffe1;
    pub const CTRL: u32 = 0xffe3;
    pub const ALT: u32 = 0xffe9;
    pub const SUPER: u32 = 0xffeb;
    pub const F1: u32 = 0xffbe;
}

pub struct RemoteInput {
    /// 上一次发出去的归一化位置，相同就不发，静止时零流量。
    last_pos: Option<(f32, f32)>,
    /// 左 / 右 / 中三个键当前在主机上是不是按着的。
    buttons: [bool; 3],
    /// 主机上还按着哪些键（keysym）。松开时按这份名单补 keyup —— 只靠事件里
    /// 的修饰键状态判断是不够的：先松 Ctrl 再松 C，松开事件里 `ctrl` 已经是
    /// false，v0.8.0 就是这样把 C 永久留在按下状态的。
    sent: HashSet<u32>,
}

impl Default for RemoteInput {
    fn default() -> Self {
        Self { last_pos: None, buttons: [false; 3], sent: HashSet::new() }
    }
}

impl RemoteInput {
    /// 换会话时调用：上一路的按下状态不算数了。
    pub fn reset(&mut self) {
        self.last_pos = None;
        self.buttons = [false; 3];
        self.sent.clear();
    }

    /// 把这一帧的输入交给主机。
    ///
    /// `resp` 是覆盖画面矩形的那块可交互区域，`rect` 是画面本身（不含黑边）。
    pub fn pump(&mut self, ctx: &egui::Context, resp: &Response, rect: egui::Rect, session: &Session, capture_system_keys: bool) {
        // 被键盘钩子吞掉的系统组合键（Alt+Tab、Win+…）走这条路进主机：
        // egui 压根收不到它们，不从这里补就等于按了没反应。
        for (keysym, pressed) in crate::keyhook::drain() {
            if pressed {
                if self.sent.insert(keysym) {
                    session.send_key(keysym, true);
                }
            } else if self.sent.remove(&keysym) {
                session.send_key(keysym, false);
            }
        }

        let focused = ctx.input(|i| i.focused);
        if !focused {
            // 失焦了就别再往里发，也别让主机以为键还按着。
            self.release_all(session);
            return;
        }
        if rect.width() <= 1.0 || rect.height() <= 1.0 {
            return;
        }

        // 按着键拖出画面时仍然要跟：egui 在 CursorLeft 时会清掉 hover_pos，
        // 但拖动期间 interact_pos 会留住最后一次交互位置；Windows 也会把
        // 窗口外的移动事件继续发给按下时捕获鼠标的那个窗口。
        let dragging = resp.is_pointer_button_down_on()
            || resp.dragged()
            || self.buttons.iter().any(|&b| b);
        let (pos, downs, events, alt_or_ctrl) = ctx.input(|i| {
            let p = if dragging {
                i.pointer.hover_pos().or_else(|| i.pointer.interact_pos())
            } else {
                i.pointer.hover_pos()
            };
            // Win 键不在 `Modifiers` 里（egui 只有 alt/ctrl/shift/cmd），要么从
            // 键盘状态问，要么问钩子 —— 按着 Win 时的键必须当成系统组合处理。
            let win = i.key_down(Key::SuperLeft) || i.key_down(Key::SuperRight);
            (
                p,
                [
                    i.pointer.button_down(PointerButton::Primary),
                    i.pointer.button_down(PointerButton::Secondary),
                    i.pointer.button_down(PointerButton::Middle),
                ],
                i.events.clone(),
                i.modifiers.ctrl || i.modifiers.alt || win || crate::keyhook::win_down(),
            )
        });

        // 指针在画面上，或者正按着拖出去（拖动要继续跟）。
        let inside = pos.map(|p| rect.contains(p)).unwrap_or(false) || dragging;

        // —— 位置 ——
        if let Some(p) = pos {
            if inside {
                let (nx, ny) = map_pointer(p, rect, dragging);
                let moved = match self.last_pos {
                    Some((lx, ly)) => (lx - nx).abs() > 0.0004 || (ly - ny).abs() > 0.0004,
                    None => true,
                };
                if moved {
                    self.last_pos = Some((nx, ny));
                    session.send_mouse(MouseEvent::MoveTo { x: nx, y: ny });
                }
            }
        }

        // —— 三个键 ——
        //
        // 按下要「在画面上」才算数（免得在本机别处点一下就把主机点了），
        // 松开则无论如何都要发：拖到窗口外松手也得让主机收手。
        let wanted = [
            downs[0] && (inside || self.buttons[0]),
            downs[1] && (inside || self.buttons[1]),
            downs[2] && (inside || self.buttons[2]),
        ];
        let kinds = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];
        for i in 0..3 {
            if wanted[i] != self.buttons[i] {
                self.buttons[i] = wanted[i];
                session.send_mouse(MouseEvent::Button { button: kinds[i], pressed: wanted[i] });
            }
        }

        // —— 滚轮与键盘 ——
        let win_held = ctx.input(|i| i.key_down(Key::SuperLeft) || i.key_down(Key::SuperRight))
            || crate::keyhook::win_down();
        for ev in events {
            match ev {
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if !inside {
                        continue;
                    }
                    // 主机的 Scroll 收的是「手指走了多少像素」，40 px 算一格
                    // （一格 120）。这里按 egui 的单位换算回像素量。
                    let scale = match unit {
                        egui::MouseWheelUnit::Point => 0.8,
                        egui::MouseWheelUnit::Line => 14.0,
                        egui::MouseWheelUnit::Page => 400.0,
                    };
                    // egui 的 y 正方向是「内容往下走」（往上滚），主机是往下滚为正。
                    let (dx, dy) = (delta.x * scale, -delta.y * scale);
                    if dx != 0.0 || dy != 0.0 {
                        session.send_mouse(MouseEvent::Scroll { dx, dy });
                    }
                }
                egui::Event::Text(text) => {
                    // 按住 Ctrl/Alt 时下面已经按组合键发了，这里不能再打一遍。
                    if alt_or_ctrl {
                        continue;
                    }
                    for ch in text.chars() {
                        let keysym = char_keysym(ch);
                        session.send_key(keysym, true);
                        session.send_key(keysym, false);
                    }
                }
                egui::Event::Key { key, pressed, modifiers, .. } => {
                    // 判定与记账都在 `key_action` 里，好让单测覆盖「先松 Ctrl
                    // 再松 C」这类顺序问题。
                    if let Some((keysym, pressed)) = key_action(
                        key,
                        pressed,
                        modifiers,
                        capture_system_keys,
                        win_held,
                        &mut self.sent,
                    ) {
                        session.send_key(keysym, pressed);
                    }
                }
                _ => {}
            }
        }
    }

    /// 把所有还在按着的键松开。失焦、断开、退回列表时都要调。
    pub fn release_all(&mut self, session: &Session) {
        let kinds = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];
        for i in 0..3 {
            if self.buttons[i] {
                self.buttons[i] = false;
                session.send_mouse(MouseEvent::Button { button: kinds[i], pressed: false });
            }
        }
        // 键盘同样要收手。Alt+Tab 切走时 Alt 早就发给主机了，以前这里只松
        // 鼠标，Alt 就永久留在按下状态：之后每注入一个字符主机都当成 Alt
        // 组合，表现是"远程键盘忽然全乱"，只能重连（v0.8.1）。
        for keysym in self.sent.drain() {
            session.send_key(keysym, false);
        }
    }
}

/// 一条按键事件 → 要不要发给主机、发哪个 keysym。
///
/// 返回 `None` 表示这次不发。`sent` 是"主机上按着哪些键"的账本，进和出都在
/// 这里记账，所以松开时不依赖事件自己的修饰键状态 —— 这正是 v0.8.0 卡键的
/// 根因（先松 Ctrl 再松 C，松开事件里已经没有 ctrl 了）。
fn key_action(
    key: Key,
    pressed: bool,
    modifiers: egui::Modifiers,
    capture_system_keys: bool,
    win_held: bool,
    sent: &mut HashSet<u32>,
) -> Option<(u32, bool)> {
    // Ctrl+Alt+Shift+Q 是本地退出组合键，转发过去会把主机上的程序一起关掉。
    if key == Key::Q && modifiers.ctrl && modifiers.alt && modifiers.shift {
        return None;
    }
    // Alt+F4 同理：留给本地关观看端，不转给主机（钩子那边也放行它）。
    // 以前连主机一起关，用户在客户端按 Alt+F4 反而退不出去（v0.8.2）。
    if key == Key::F4 && modifiers.alt {
        return None;
    }
    let special = special_keysym(key);
    // 组合键用的键码：字母不带 Shift、数字用本身，和主机端 VK 表对得上。
    let command = command_keysym(key);
    // Alt / Win 参与的就是系统组合（Alt+Tab、Win+R），开关关掉时整组放行。
    let system = modifiers.alt
        || win_held
        || matches!(key, Key::SuperLeft | Key::SuperRight);

    if pressed {
        if !capture_system_keys && system {
            return None;
        }
        let keysym = match special {
            Some(k) => k,
            None => {
                // 其余可打印键平时交给 `Event::Text`（否则一个字打两遍），
                // 只有按住 Ctrl/Alt/Win 时才在这里发键码。
                if !(modifiers.ctrl || modifiers.alt || win_held) {
                    return None;
                }
                command?
            }
        };
        // 已经在按着就不重复发（长按会连发 Key 事件）。
        if !sent.insert(keysym) {
            return None;
        }
        Some((keysym, true))
    } else {
        // 松开：只要账上有就补一条 keyup，不管现在修饰键是什么状态。
        let keysym = special.or(command)?;
        if !sent.remove(&keysym) {
            return None;
        }
        Some((keysym, false))
    }
}

/// 可打印字符的 keysym：Latin-1 直接就是码点，其余走 Unicode 前缀。
///
/// 和安卓端 `Keysyms.forChar` 一致。主机端 `keysym_to_vk` 对 ASCII 里的字母和
/// 数字会翻成虚拟键码（所以 Shift 状态由主机自己的键盘状态决定），其余字符
/// 走 Unicode 注入，中文、标点都能到。
fn char_keysym(c: char) -> u32 {
    let cp = c as u32;
    match cp {
        0x20..=0x7e | 0xa0..=0xff => cp,
        _ => 0x0100_0000 + cp,
    }
}

/// 不经过 `Event::Text` 的那些键：修饰键、方向键、功能键、编辑键。
fn special_keysym(key: Key) -> Option<u32> {
    Some(match key {
        Key::Backspace => ks::BACKSPACE,
        Key::Tab => ks::TAB,
        Key::Enter => ks::RETURN,
        Key::Escape => ks::ESCAPE,
        Key::Delete => ks::DELETE,
        Key::Insert => ks::INSERT,
        Key::Home => ks::HOME,
        Key::End => ks::END,
        Key::ArrowLeft => ks::LEFT,
        Key::ArrowUp => ks::UP,
        Key::ArrowRight => ks::RIGHT,
        Key::ArrowDown => ks::DOWN,
        Key::PageUp => ks::PAGE_UP,
        Key::PageDown => ks::PAGE_DOWN,
        Key::ShiftLeft | Key::ShiftRight => ks::SHIFT,
        Key::ControlLeft | Key::ControlRight => ks::CTRL,
        Key::AltLeft | Key::AltRight => ks::ALT,
        Key::SuperLeft | Key::SuperRight => ks::SUPER,
        // 主机只认 F1..F12（0xffbe..=0xffc9），再往后的键一个都不映射，
        // 硬发过去会被当成 Unicode 码点乱打，所以干脆不发。
        Key::F1 => ks::F1,
        Key::F2 => ks::F1 + 1,
        Key::F3 => ks::F1 + 2,
        Key::F4 => ks::F1 + 3,
        Key::F5 => ks::F1 + 4,
        Key::F6 => ks::F1 + 5,
        Key::F7 => ks::F1 + 6,
        Key::F8 => ks::F1 + 7,
        Key::F9 => ks::F1 + 8,
        Key::F10 => ks::F1 + 9,
        Key::F11 => ks::F1 + 10,
        Key::F12 => ks::F1 + 11,
        _ => return None,
    })
}

/// 按住 Ctrl/Alt 时要发出去的键：字母用不带 Shift 的键码，数字用本身。
///
/// `Key::name()` 对字母给 "A"、对数字键给 "0"，正好能直接取。
fn command_keysym(key: Key) -> Option<u32> {
    if key == Key::Space {
        return Some(' ' as u32);
    }
    let name = key.name().as_bytes();
    if name.len() != 1 {
        return None;
    }
    let c = name[0];
    if c.is_ascii_uppercase() {
        return Some(c.to_ascii_lowercase() as u32);
    }
    if c.is_ascii_digit() {
        return Some(c as u32);
    }
    None
}

/// 画面坐标 → 主机用的归一化坐标。
///
/// 没按键时和以前一样夹在 0..1，免得在本机窗口别处晃鼠标就把远端指针带跑。
/// 按住拖动时放到 -1..2：越界值到了主机 `move_to()` 就是"跨过这条屏边"，
/// Windows 用 `MOUSEEVENTF_VIRTUALDESK` 把指针送进相邻那块屏。范围与主机
/// `protocol::parse_client_payload` 一致，两边一起防止离谱坐标。
fn map_pointer(p: egui::Pos2, rect: egui::Rect, dragging: bool) -> (f32, f32) {
    let (lo, hi) = if dragging { (-1.0, 2.0) } else { (0.0, 1.0) };
    (
        ((p.x - rect.left()) / rect.width()).clamp(lo, hi),
        ((p.y - rect.top()) / rect.height()).clamp(lo, hi),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 拖出画面右缘必须能给出 >1 的坐标，否则主机永远收不到"跨屏"指令。
    /// 只移动不按键时仍夹在画面内，这条是防误触的边界。
    #[test]
    fn drag_can_push_the_pointer_past_the_frame_edge() {
        let rect = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(200.0, 100.0));
        assert_eq!(map_pointer(egui::pos2(200.0, 100.0), rect, false), (0.5, 0.5));
        assert_eq!(map_pointer(egui::pos2(400.0, 100.0), rect, false), (1.0, 0.5));
        let (x, y) = map_pointer(egui::pos2(400.0, 100.0), rect, true);
        assert!((x - 1.5).abs() < 1e-6, "x={x}");
        assert!((y - 0.5).abs() < 1e-6, "y={y}");
        // 左侧邻屏：负值同样要保住，并且两端都有安全上限。
        assert_eq!(map_pointer(egui::pos2(-100.0, 50.0), rect, true).0, -1.0);
        assert_eq!(map_pointer(egui::pos2(1000.0, 50.0), rect, true).0, 2.0);
    }

    #[test]
    fn printable_chars_match_the_android_table() {
        // Latin-1 直接就是码点：主机端 keysym_to_vk 会把字母数字翻成虚拟键码，
        // 其余走 Unicode 注入。
        assert_eq!(char_keysym('a'), 0x61);
        assert_eq!(char_keysym('A'), 0x41);
        assert_eq!(char_keysym('1'), 0x31);
        assert_eq!(char_keysym(' '), 0x20);
        assert_eq!(char_keysym('!'), 0x21);
        // 非 Latin-1 必须带 Unicode 前缀，否则主机端会当成别的键。
        assert_eq!(char_keysym('中'), 0x0100_0000 + 0x4e2d);
        assert_eq!(char_keysym('é'), 0xe9);
    }

    #[test]
    fn special_keys_use_classic_x11_keysyms() {
        assert_eq!(special_keysym(Key::Backspace), Some(0xff08));
        assert_eq!(special_keysym(Key::Tab), Some(0xff09));
        assert_eq!(special_keysym(Key::Enter), Some(0xff0d));
        assert_eq!(special_keysym(Key::Delete), Some(0xffff));
        assert_eq!(special_keysym(Key::ArrowLeft), Some(0xff51));
        assert_eq!(special_keysym(Key::ArrowUp), Some(0xff52));
        assert_eq!(special_keysym(Key::ArrowRight), Some(0xff53));
        assert_eq!(special_keysym(Key::ArrowDown), Some(0xff54));
        assert_eq!(special_keysym(Key::ControlLeft), Some(0xffe3));
        assert_eq!(special_keysym(Key::ControlRight), Some(0xffe3));
        assert_eq!(special_keysym(Key::ShiftLeft), Some(0xffe1));
        assert_eq!(special_keysym(Key::AltLeft), Some(0xffe9));
        assert_eq!(special_keysym(Key::F1), Some(0xffbe));
        assert_eq!(special_keysym(Key::F12), Some(0xffc9));
        // 主机只认到 F12，再往后一个都不发，否则会被当成 Unicode 码点乱打。
        assert_eq!(special_keysym(Key::F13), None);
        // 字母/数字/可打印字符不在这条路上（否则会和 Event::Text 打两遍）。
        assert_eq!(special_keysym(Key::A), None);
        assert_eq!(special_keysym(Key::Space), None);
    }

    #[test]
    fn command_keys_are_unshifted_virtual_keys() {
        // Ctrl+C / Ctrl+Z 的键码必须是小写字母，主机端才翻得成 VK_C / VK_Z。
        assert_eq!(command_keysym(Key::C), Some('c' as u32));
        assert_eq!(command_keysym(Key::Z), Some('z' as u32));
        assert_eq!(command_keysym(Key::Num1), Some('1' as u32));
        assert_eq!(command_keysym(Key::Space), Some(' ' as u32));
    }

    fn ctrl() -> egui::Modifiers {
        egui::Modifiers { ctrl: true, ..Default::default() }
    }

    /// 先松 Ctrl 再松 C，C 也必须松开。
    ///
    /// v0.8.0 只在"当前按着 Ctrl/Alt"时才发键码，松开 C 时 ctrl 已经是 false，
    /// 一个字节都不发 —— 主机那边 VK_C 永久按下，之后所有按键都带上 C。
    #[test]
    fn ctrl_combo_releases_in_either_order() {
        let mut sent = HashSet::new();
        // 顺序一：Ctrl↓ C↓ C↑ Ctrl↑
        assert_eq!(key_action(Key::ControlLeft, true, ctrl(), true, false, &mut sent), Some((0xffe3, true)));
        assert_eq!(key_action(Key::C, true, ctrl(), true, false, &mut sent), Some(('c' as u32, true)));
        assert_eq!(key_action(Key::C, false, ctrl(), true, false, &mut sent), Some(('c' as u32, false)));
        assert_eq!(key_action(Key::ControlLeft, false, ctrl(), true, false, &mut sent), Some((0xffe3, false)));
        assert!(sent.is_empty(), "账本必须清干净");

        // 顺序二：Ctrl↓ C↓ Ctrl↑ C↑（C 的松开事件里已经没有 ctrl）
        assert!(key_action(Key::ControlLeft, true, ctrl(), true, false, &mut sent).is_some());
        assert!(key_action(Key::C, true, ctrl(), true, false, &mut sent).is_some());
        assert_eq!(
            key_action(Key::ControlLeft, false, egui::Modifiers::NONE, true, false, &mut sent),
            Some((0xffe3, false))
        );
        assert_eq!(
            key_action(Key::C, false, egui::Modifiers::NONE, true, false, &mut sent),
            Some(('c' as u32, false)),
            "松开 C 时不能因为 ctrl 已松开就吞掉 keyup"
        );
        assert!(sent.is_empty());
    }

    /// Alt+F4 必须能关掉本地客户端，且不能顺手把主机程序也关掉。
    #[test]
    fn alt_f4_stays_local() {
        let mut sent = HashSet::new();
        let alt = egui::Modifiers { alt: true, ..Default::default() };
        assert_eq!(key_action(Key::F4, true, alt, true, false, &mut sent), None);
        assert_eq!(key_action(Key::F4, false, alt, true, false, &mut sent), None);
        assert!(sent.is_empty());
    }

    /// 关掉「捕获系统快捷键」时 Alt/Win 组合整组放行，普通 Ctrl 组合照旧转发。
    #[test]
    fn system_combos_pass_through_when_capture_is_off() {
        let mut sent = HashSet::new();
        let alt = egui::Modifiers { alt: true, ..Default::default() };
        assert_eq!(key_action(Key::Tab, true, alt, false, false, &mut sent), None);
        assert_eq!(key_action(Key::AltLeft, true, alt, false, false, &mut sent), None);
        assert_eq!(key_action(Key::R, true, egui::Modifiers::NONE, false, true, &mut sent), None);
        assert!(sent.is_empty(), "放行的键不能留在账本里，否则会凭空发 keyup");

        // Ctrl+C 只涉及 Ctrl，开关关着也要转发。
        assert_eq!(
            key_action(Key::C, true, ctrl(), false, false, &mut sent),
            Some(('c' as u32, true))
        );
        // 开关打开时 Alt+Tab 才走主机。
        assert_eq!(
            key_action(Key::Tab, true, alt, true, false, &mut sent),
            Some((0xff09, true))
        );
    }

    /// 长按时 egui 会重复发按下事件，不能每次都往主机塞一条 keydown。
    #[test]
    fn repeated_press_is_sent_once() {
        let mut sent = HashSet::new();
        assert!(key_action(Key::ArrowLeft, true, egui::Modifiers::NONE, true, false, &mut sent).is_some());
        assert_eq!(key_action(Key::ArrowLeft, true, egui::Modifiers::NONE, true, false, &mut sent), None);
        assert_eq!(
            key_action(Key::ArrowLeft, false, egui::Modifiers::NONE, true, false, &mut sent),
            Some((0xff51, false))
        );
    }

    /// 本地退出组合键永远不外发。
    #[test]
    fn local_quit_combo_is_never_forwarded() {
        let mut sent = HashSet::new();
        let all = egui::Modifiers { ctrl: true, alt: true, shift: true, ..Default::default() };
        assert_eq!(key_action(Key::Q, true, all, true, false, &mut sent), None);
    }
}
