//! 系统快捷键的本地拦截（v0.8.1）。
//!
//! 「捕获系统键盘快捷键」这个开关以前只做了一半：把 Alt+Tab / Win 键**转发**
//! 给主机，却没挡住 Windows 自己。结果是开一次 Alt+Tab，本地切换器和主机的
//! 切换器同时弹出来；按 Win 则是两边一起开开始菜单。原因不在转发逻辑，而在于
//! 应用层根本拦不住这些组合：Alt+Tab 由外壳（explorer）在消息派发之前处理，
//! 窗口只能"看到"按键，没有否决权。
//!
//! 唯一能真正吞掉它们的办法是装一个**低级键盘钩子**（`WH_KEYBOARD_LL`），
//! 它在输入送进系统队列之前拿到事件，回调返回 1 就等于"这次按键不存在"。
//! 这里只在三种条件同时成立时才干活：正在串流、窗口有焦点、开关打开。其余
//! 时间钩子直接放行，代价是一次函数调用。
//!
//! 被吞掉的按键不能就这么消失 —— egui 收不到它们，转发路径也就断了。所以
//! 回调把 `(keysym, 按下)` 塞进队列，由 `remote_input::pump` 每帧取走，和
//! 从 egui 来的按键走同一条发送路径。
//!
//! 只吞这几类，别的一概放行：
//! * Win 键本身，以及按着 Win 时的任何键（Win+R / Win+E / Win+D…）；
//! * 按着 Alt 的 Tab / Esc / F4 / Space（任务切换、切换窗口、关闭、系统菜单）。
//!
//! Ctrl+Alt+Shift+Q 是本地退出组合键，不在上面任何一类里，照旧本机生效。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// 当前是否应该拦截。由界面每帧根据「串流中 && 有焦点 && 开关开」刷新。
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Win 键是否按着。钩子自己维护，因为 Win 的按下事件被我们吞了，egui 看不到。
static WIN_DOWN: AtomicBool = AtomicBool::new(false);
/// 被吞掉、待转发的按键。
static QUEUE: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());

/// 把钩子切到「拦截」或「放行」。
///
/// 真正安装/卸载钩子比只翻一个布尔值贵，但只在进出串流时各发生一次；反过来，
/// 常驻钩子会给**整个系统**的每一次按键都加一层回调，代价不划算。
pub fn set_active(active: bool) {
    imp::set_active(active);
}

/// 取走这一帧攒下的系统组合键。元素是 `(keysym, 是否按下)`。
pub fn drain() -> Vec<(u32, bool)> {
    match QUEUE.lock() {
        Ok(mut q) => std::mem::take(&mut *q),
        Err(_) => Vec::new(),
    }
}

/// Win 键当前是否按着（钩子吞掉了按下事件，键盘转发要靠这个判断组合键）。
pub fn win_down() -> bool {
    WIN_DOWN.load(Ordering::Relaxed)
}

/// 把一次被吞掉的按键放进队列。钩子线程和主线程共用。
fn push(keysym: u32, pressed: bool) {
    if let Ok(mut q) = QUEUE.lock() {
        // 上限只是防御：正常使用每帧最多几个，攒到几百说明主线程卡住了，
        // 这时候再往里塞也没有意义。
        if q.len() < 256 {
            q.push((keysym, pressed));
        }
    }
}

/// 虚拟键码 → X11 keysym。只需要覆盖「会被吞掉的那几类」。
#[cfg(windows)]
fn vk_to_keysym(vk: u32) -> Option<u32> {
    Some(match vk {
        // A..Z / 0..9
        0x41..=0x5a => (vk as u8).to_ascii_lowercase() as u32,
        0x30..=0x39 => vk as u32,
        0x08 => 0xff08, // Backspace
        0x09 => 0xff09, // Tab
        0x0d => 0xff0d, // Enter
        0x1b => 0xff1b, // Esc
        0x20 => 0x0020, // Space
        0x21 => 0xff55, // PageUp
        0x22 => 0xff56, // PageDown
        0x23 => 0xff57, // End
        0x24 => 0xff50, // Home
        0x25 => 0xff51, // ←
        0x26 => 0xff52, // ↑
        0x27 => 0xff53, // →
        0x28 => 0xff54, // ↓
        0x2d => 0xff63, // Insert
        0x2e => 0xffff, // Delete
        0x5b | 0x5c => 0xffeb, // Win
        0x70..=0x7b => 0xffbe + (vk - 0x70), // F1..F12
        0xa0 | 0xa1 => 0xffe1, // Shift
        0xa2 | 0xa3 => 0xffe3, // Ctrl
        0xa4 | 0xa5 => 0xffe9, // Alt
        _ => return None,
    })
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::sync::Mutex;

    use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, MSG,
        PM_NOREMOVE, WH_KEYBOARD_LL,
        WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    use super::{push, vk_to_keysym, ACTIVE, WIN_DOWN};

    /// 钩子线程的句柄：关掉时给它发 WM_QUIT，让它在自己的消息循环里收尾。
    struct Running {
        tid: u32,
        join: Option<std::thread::JoinHandle<()>>,
    }

    static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

    pub fn set_active(active: bool) {
        if active == ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // 关掉期间 Win 的抬起事件是走 egui 而不是钩子的，状态会残留成"一直按着"，
        // 下一次开启后所有键都被当成 Win 组合吞掉，连退出组合键都到不了窗口。
        WIN_DOWN.store(false, Ordering::Relaxed);
        if active {
            match install() {
                Ok(running) => {
                    *RUNNING.lock().unwrap() = Some(running);
                    ACTIVE.store(true, Ordering::Relaxed);
                    log::info!("系统快捷键拦截：已开启");
                }
                Err(e) => {
                    // 装不上也不致命：退回到"只转发不拦截"的老行为。
                    ACTIVE.store(false, Ordering::Relaxed);
                    log::warn!("系统快捷键拦截开启失败：{e}");
                }
            }
        } else {
            ACTIVE.store(false, Ordering::Relaxed);
            let running = RUNNING.lock().unwrap().take();
            if let Some(mut r) = running {
                unsafe {
                    let _ = PostThreadMessageW(r.tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                if let Some(j) = r.join.take() {
                    let _ = j.join();
                }
                log::info!("系统快捷键拦截：已关闭");
            }
        }
    }

    fn install() -> Result<Running, String> {
        let (tx, rx) = mpsc::channel::<u32>();
        let join = std::thread::Builder::new()
            .name("keyhook".into())
            .spawn(move || unsafe {
                // 先把线程的消息队列建起来：`PostThreadMessageW` 在队列不存在时
                // 会直接失败，关钩子那一步就会卡在 join 上（界面跟着冻住）。
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let hook = match SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(callback),
                    None,
                    0,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(0);
                        log::warn!("SetWindowsHookExW 失败：{e}");
                        return;
                    }
                };
                let _ = tx.send(GetCurrentThreadId());
                // 低级键盘钩子要求安装线程自己跑消息循环，否则系统不再回调。
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = UnhookWindowsHookEx(hook);
            })
            .map_err(|e| e.to_string())?;

        let tid = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|_| "钩子线程没有启动".to_string())?;
        if tid == 0 {
            let _ = join.join();
            return Err("钩子没有装上（可能被安全软件拦了）".into());
        }
        Ok(Running { tid, join: Some(join) })
    }

    unsafe extern "system" fn callback(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code < 0 || !ACTIVE.load(Ordering::Relaxed) {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let down = wparam.0 as u32 == WM_SYSKEYDOWN || wparam.0 as u32 == 0x0100; // WM_KEYDOWN
        let up = wparam.0 as u32 == WM_SYSKEYUP || wparam.0 as u32 == WM_KEYUP;
        if !down && !up {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        let vk = kb.vkCode;

        // Win 键自己：状态必须先记下来，后面按着 Win 的键都靠它判断。
        if vk == 0x5b || vk == 0x5c {
            WIN_DOWN.store(down, Ordering::Relaxed);
        }
        let alt_down = kb.flags.0 & 0x20 != 0; // LLKHF_ALTDOWN
        let win_held = WIN_DOWN.load(Ordering::Relaxed);

        // 按着 Win 的键，以及偶尔漏掉状态的孤键，一起吞。
        let system = win_held || vk == 0x5b || vk == 0x5c;
        // Alt+F4 故意不吞：它是 Windows 的"关掉这个窗口"，用户按它就是想退出
        // 观看端。吞掉转给主机会造成"本地关不掉、主机程序被关"的双重坑（v0.8.2）。
        // Ctrl+Alt+Shift+Q 也不吞，那是本地的断开快捷键。
        let alt_menu = alt_down && matches!(vk, 0x09 | 0x1b | 0x20); // Tab Esc Space
        if vk == 0x73 || (vk == 0x51 && alt_down) {
            return CallNextHookEx(None, code, wparam, lparam);
        }
        if !system && !alt_menu {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        if let Some(keysym) = vk_to_keysym(vk) {
            push(keysym, down);
        }
        // 1 = 这次按键就此结束，外壳和窗口都收不到。
        LRESULT(1)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn set_active(_active: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 被吞掉的键必须留下可翻译的 keysym，否则主机那边等于没收到。
    #[cfg(windows)]
    #[test]
    fn swallowed_keys_have_keysyms() {
        assert_eq!(vk_to_keysym(0x09), Some(0xff09)); // Tab
        assert_eq!(vk_to_keysym(0x1b), Some(0xff1b)); // Esc
        assert_eq!(vk_to_keysym(0x5b), Some(0xffeb)); // Win
        assert_eq!(vk_to_keysym(0x52), Some('r' as u32)); // Win+R
        assert_eq!(vk_to_keysym(0x45), Some('e' as u32)); // Win+E
        assert_eq!(vk_to_keysym(0x73), Some(0xffbe + 3)); // F4
    }

    /// 队列是先进先出的，主线程取一次就拿空。
    #[test]
    fn queue_drains_once() {
        push(0xff09, true);
        push(0xff09, false);
        let got = drain();
        assert_eq!(got, vec![(0xff09, true), (0xff09, false)]);
        assert!(drain().is_empty());
    }
}
