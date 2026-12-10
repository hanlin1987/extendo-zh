//! 托盘图标（v0.4.7）：让副屏窗口最小化/关闭后还找得回来。
//!
//! 副屏是常驻的东西 —— 用户点叉往往只是"先收起来，回头再开"，不是要结束
//! 串流。所以在客户端：关闭窗口 = 收进托盘（会话继续跑），托盘图标左键
//! 点击 = 窗口回来并前置，右键 = 显示窗口 / 退出。
//!
//! 之前客户端根本没有托盘，最小化到任务栏之后窗口被别的窗口盖住或落到
//! 任务栏缩略图后面，用户点"那个图标"什么都不会发生，看起来像程序死了。
//!
//! 非 Windows 平台这里是空实现：Linux/macOS 上关窗就是退出，和以前一样。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// 窗口该不该可见。托盘点击置 true，GUI 隐藏窗口时置 false。
static VISIBLE: AtomicBool = AtomicBool::new(true);
/// 用户从托盘菜单选了「退出」：这一次 Close 是真的退出，不要再拦。
static QUIT: AtomicBool = AtomicBool::new(false);

/// 托盘线程拿它把窗口叫回来。`egui::Context` 可以在任意线程发命令。
/// 只存一次：进程里只有一个 root viewport，永远同一个 ctx。
static CONTEXT: OnceLock<egui::Context> = OnceLock::new();

pub fn quitting() -> bool {
    QUIT.load(Ordering::Relaxed)
}

/// 窗口是否被我们认为"应该显示"。托盘点击后为 true，GUI 收进托盘后为 false。
pub fn wants_visible() -> bool {
    VISIBLE.load(Ordering::Relaxed)
}

pub fn hide() {
    VISIBLE.store(false, Ordering::Relaxed);
}

/// 每帧调用一次，把当前 ctx 交给托盘线程（第一次之后是空操作）。
pub fn attach(ctx: &egui::Context) {
    let _ = CONTEXT.set(ctx.clone());
}

fn context() -> Option<egui::Context> {
    CONTEXT.get().cloned()
}

/// 让窗口回来：取消最小化、显示、前置。
fn show_window() {
    VISIBLE.store(true, Ordering::Relaxed);
    if let Some(ctx) = context() {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }
}

/// 真退出：先放行 Close，再让 GUI 关窗。
fn quit() {
    QUIT.store(true, Ordering::Relaxed);
    VISIBLE.store(true, Ordering::Relaxed);
    if let Some(ctx) = context() {
        // 隐藏的窗口收不到 Close 的常规路径，先让它可见再关。
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ctx.request_repaint();
    }
    imp::stop();
}

pub fn start() {
    if let Err(e) = imp::start() {
        log::info!("托盘图标不可用（{e:#}）；关闭窗口会直接退出");
    }
}

/// 收进托盘后的第一句解释：否则用户只知道"窗口不见了"。
pub fn notify_hidden() {
    imp::notify("Extendo 客户端", "已收进托盘，串流继续。左键点图标恢复窗口，右键可退出。");
}

// ---------------------------------------------------------------------------
// Windows

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
    use std::sync::mpsc;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::*;

    use super::{quit, show_window};

    /// 托盘回调消息：`WM_APP + 1`，和 host 同一套约定。
    const CALLBACK: u32 = WM_APP + 1;
    const OPEN: usize = 1;
    const EXIT: usize = 2;

    static WINDOW: AtomicIsize = AtomicIsize::new(0);
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    fn base(hwnd: HWND) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        for (dst, src) in nid.szTip.iter_mut().zip("Extendo 客户端".encode_utf16()) {
            *dst = src;
        }
        nid
    }

    fn add_icon(hwnd: HWND) -> bool {
        let mut nid = base(hwnd);
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = CALLBACK;
        unsafe {
            let module = GetModuleHandleW(None).unwrap_or_default();
            // 托盘用和任务栏一样大的小图标，缩放交给 Windows。
            let size = GetSystemMetrics(SM_CXSMICON);
            // build.rs 把 app 图标写成资源 id 1。
            nid.hIcon = LoadImageW(
                Some(module.into()),
                PCWSTR(std::ptr::without_provenance(1)),
                IMAGE_ICON,
                size,
                size,
                LR_DEFAULTCOLOR,
            )
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
            Shell_NotifyIconW(NIM_ADD, &nid).as_bool()
        }
    }

    /// 第一次收进托盘时弹一条气泡（NIF_INFO）。之后不再打扰。
    pub fn notify(title: &str, body: &str) {
        let raw = WINDOW.load(Ordering::Relaxed);
        if raw == 0 {
            return;
        }
        let hwnd = HWND(raw as *mut _);
        let mut nid = base(hwnd);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        for (dst, src) in nid.szInfoTitle.iter_mut().zip(title.encode_utf16()) {
            *dst = src;
        }
        for (dst, src) in nid.szInfo.iter_mut().zip(body.encode_utf16()) {
            *dst = src;
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn show_menu(hwnd: HWND) {
        use windows::core::w;
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, OPEN, w!("显示窗口"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, EXIT, w!("退出"));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // 不抢焦点菜单点外面不会关。
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                Some(0),
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            match cmd.0 as usize {
                OPEN => show_window(),
                EXIT => quit(),
                _ => {}
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == CALLBACK {
            match (lparam.0 & 0xffff) as u32 {
                // 左键：单击就回来。用户抱怨的正是"点了没反应"，双响应只会更慢。
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_window(),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            return LRESULT(0);
        }
        if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::Relaxed) {
            // 资源管理器重启过，图标被清了，重新挂上。
            add_icon(hwnd);
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub fn start() -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("viewer-tray".into())
            .spawn(move || unsafe {
                use windows::core::w;
                let module = GetModuleHandleW(None).unwrap_or_default();
                let class = w!("ExtendoViewerTray");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: module.into(),
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                TASKBAR_CREATED.store(
                    RegisterWindowMessageW(w!("TaskbarCreated")),
                    Ordering::Relaxed,
                );
                let hwnd = match CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class,
                    w!("Extendo 客户端"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(module.into()),
                    None,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(anyhow::anyhow!("{e}")));
                        return;
                    }
                };
                if !add_icon(hwnd) {
                    let _ = tx.send(Err(anyhow::anyhow!("任务栏拒绝了这个图标")));
                    let _ = DestroyWindow(hwnd);
                    return;
                }
                WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
                let _ = tx.send(Ok(()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })?;
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("超时")))
    }

    pub fn stop() {
        let raw = WINDOW.swap(0, Ordering::Relaxed);
        if raw != 0 {
            let nid = base(HWND(raw as *mut _));
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 其他平台：没有托盘，关窗即退出（保持旧行为）。

#[cfg(not(windows))]
mod imp {
    pub fn start() -> anyhow::Result<()> {
        Err(anyhow::anyhow!("这个平台没有托盘实现"))
    }

    pub fn stop() {}

    pub fn notify(_title: &str, _body: &str) {}
}
