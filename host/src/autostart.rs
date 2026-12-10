//! 客户端连上时自动启动用户配置的程序，最后一个客户端断开后延迟关闭（v0.7.1）。
//!
//! 触发点在 server.rs：第一个客户端会话建立时发 `Connected`，最后一个会话
//! 收尾（`end_session` 里 `sessions` 已空）时发 `Disconnected`。监督线程
//! 独立跑在这里，读设置永远是事件时刻的最新值，GUI 改完立即生效。
//!
//! 防重复三道闸：
//! - exe 先查系统里同名进程是否已在运行（tasklist），在跑就跳过；
//! - 每个条目有 60 秒冷却，连不上进程名的（文档、脚本）也不会被连环拉起；
//! - 断开关闭有延迟（默认 1 分钟，可自定义），期间又有客户端连上就取消。
//!   为防"切换设备"时旧会话收尾与新会话建立之间的瞬间空档，实际等待
//!   至少 3 秒。
//!
//! v0.7.1 两处修正：
//! - exe 用 `where` 解析出完整路径，并把子进程的工作目录设到 exe 所在目录。
//!   此前裸文件名（如 sunshine.exe）会把启动者的工作目录继承下去，Sunshine
//!   这类按工作目录找 assets 的程序会因找不到资源直接退出（0x80070003）。
//! - 延迟到点后先看子进程有没有活跃的网络连接（ESTABLISHED、非回环）——
//!   像 Sunshine 被笔记本直连串流时，Extendo 看不见那个客户端，若不看连接
//!   就会把正在用的程序杀掉。有活跃连接就再等一轮，直到真的闲置才关。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::state::Shared;

/// Windows：`CREATE_NO_WINDOW`。控制台程序（sunshine.exe 这类、以及 .bat）
/// 用它启动就不弹黑框；GUI 程序本无控制台，加了也无副作用。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 同一条目两次拉起的最小间隔。
const COOLDOWN: Duration = Duration::from_secs(60);

/// 断开关闭的最短等待：盖住切换设备时旧会话收尾与新会话建立之间的空档。
const MIN_CLOSE_WAIT: Duration = Duration::from_secs(3);

#[cfg(windows)]
fn hide_console(cmd: &mut Command, silent: bool) {
    use std::os::windows::process::CommandExt;
    if silent {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command, _silent: bool) {}

enum Msg {
    Connected,
    Disconnected,
}

static WORKER: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();

/// 启动监督线程。`server::start` 调用一次；重复调用是空操作。
pub fn spawn(shared: Arc<Shared>) {
    let (tx, rx) = mpsc::channel();
    if WORKER
        .set(Mutex::new(tx))
        .is_err()
    {
        return; // 已经起过了。
    }
    std::thread::Builder::new()
        .name("autostart".into())
        .spawn(move || worker(shared, rx))
        .expect("spawn autostart thread");
}

/// 第一个客户端连上了。
pub fn connected() {
    if let Some(tx) = WORKER.get() {
        let _ = tx.lock().unwrap().send(Msg::Connected);
    }
}

/// 最后一个客户端离开了。
pub fn disconnected() {
    if let Some(tx) = WORKER.get() {
        let _ = tx.lock().unwrap().send(Msg::Disconnected);
    }
}

struct Launched {
    /// 配置里的原始路径，用于日志。
    path: String,
    child: Child,
}

fn worker(shared: Arc<Shared>, rx: Receiver<Msg>) {
    let mut children: Vec<Launched> = Vec::new();
    let mut cooldown: HashMap<String, Instant> = HashMap::new();
    loop {
        match rx.recv() {
            Ok(Msg::Connected) => launch_all(&shared, &mut children, &mut cooldown),
            Ok(Msg::Disconnected) => {
                prune_exited(&mut children);
                if children.is_empty() {
                    continue; // 没有由本功能拉起的进程，不关别人的。
                }
                let s = shared.settings();
                if !s.autostart_close {
                    continue;
                }
                // 用户设 0 分钟 = 立即；但至少等 MIN_CLOSE_WAIT，防止切换
                // 设备时旧会话收尾触发、新会话还没接上的瞬间误关。
                let wait = (s.autostart_close_min * 60.0).max(MIN_CLOSE_WAIT.as_secs_f32());
                log::info!(
                    "autostart: last viewer left, closing {} program(s) in {:.0}s",
                    children.len(),
                    wait
                );
                let mut cancelled = false;
                loop {
                    let deadline = Instant::now() + Duration::from_secs_f32(wait);
                    while Instant::now() < deadline {
                        let left = (deadline - Instant::now()).min(Duration::from_secs(1));
                        match rx.recv_timeout(left) {
                            Ok(Msg::Connected) => {
                                cancelled = true;
                                launch_all(&shared, &mut children, &mut cooldown);
                                break;
                            }
                            Ok(Msg::Disconnected) => {}
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    if cancelled {
                        break;
                    }
                    prune_exited(&mut children);
                    if children.is_empty() {
                        break; // 都自己退了，没东西可关。
                    }
                    // v0.7.1：有人还在用就不关。像 Sunshine 被笔记本直连串流时
                    // Extendo 看不见那个客户端，只看有没有活跃的网络连接。
                    if any_active(&children) {
                        log::info!(
                            "autostart: program(s) still in use, waiting another {:.0}s",
                            wait
                        );
                        continue; // 再等一轮，直到真的闲置。
                    }
                    close_all(&shared, &mut children);
                    break;
                }
            }
            Err(_) => break, // 发送端没了：Extendo 在退出。
        }
    }
}

fn launch_all(
    shared: &Arc<Shared>,
    children: &mut Vec<Launched>,
    cooldown: &mut HashMap<String, Instant>,
) {
    prune_exited(children);
    let s = shared.settings();
    for item in &s.autostart {
        let path = item.path.trim();
        if path.is_empty() {
            continue;
        }
        let now = Instant::now();
        if cooldown
            .get(path)
            .is_some_and(|t| now.duration_since(*t) < COOLDOWN)
        {
            log::info!("autostart: {path} 最近刚启动过，跳过");
            continue;
        }
        cooldown.insert(path.to_string(), now);
        launch_one(path, item.silent, children);
    }
    shared.changed();
}

fn launch_one(path: &str, silent: bool, children: &mut Vec<Launched>) {
    let p = Path::new(path);
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase());
    match ext.as_deref() {
        Some("exe") => {
            // 裸文件名/相对路径先解析成完整路径，并把工作目录设到 exe 所在
            // 目录：Sunshine 这类程序按工作目录找 assets，目录不对就起不来
            // （v0.7.0 实测 0x80070003，Platform failed to initialize）。
            let exe = resolve_exe(path).unwrap_or_else(|| p.to_path_buf());
            let image = exe
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_default();
            if proc_running(&image) {
                log::info!("autostart: {image} 已在运行，跳过");
                return;
            }
            let mut cmd = Command::new(&exe);
            if let Some(dir) = exe.parent() {
                cmd.current_dir(dir);
            }
            hide_console(&mut cmd, silent);
            match cmd.spawn() {
                Ok(child) => {
                    log::info!(
                        "autostart: 已启动 {image}（pid {}，工作目录 {}）",
                        child.id(),
                        exe.parent()
                            .map(|d| d.to_string_lossy().to_string())
                            .unwrap_or_else(|| "-".into())
                    );
                    children.push(Launched {
                        path: path.to_string(),
                        child,
                    });
                }
                Err(e) => log::warn!("autostart: 启动 {path} 失败：{e}"),
            }
        }
        Some("bat") | Some("cmd") => {
            let mut cmd = Command::new("cmd");
            cmd.args(["/c", path]);
            hide_console(&mut cmd, silent);
            match cmd.spawn() {
                Ok(child) => {
                    log::info!("autostart: 已运行脚本 {path}（pid {}）", child.id());
                    children.push(Launched {
                        path: path.to_string(),
                        child,
                    });
                }
                Err(e) => log::warn!("autostart: 运行 {path} 失败：{e}"),
            }
        }
        // 文档、媒体等交给系统默认程序打开；拿不到进程句柄，不参与自动关闭。
        _ => {
            crate::desktop::open_file(p);
            log::info!("autostart: 用默认程序打开 {path}");
        }
    }
}

/// 系统里是否已有同名进程在跑（只对 exe 做这个检查）。
#[cfg(windows)]
fn proc_running(image: &str) -> bool {
    let mut cmd = Command::new("tasklist");
    cmd.args(["/FO", "CSV", "/NH", "/FI", &format!("IMAGENAME eq {image}")]);
    hide_console(&mut cmd, true);
    match cmd.output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
            text.contains(&image.to_lowercase())
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn proc_running(_image: &str) -> bool {
    false
}

/// 裸文件名/相对路径 → Windows 实际会启动的那个完整路径。
/// `where` 的搜索顺序（当前目录 → PATH）和 CreateProcess 一致，所以结果
/// 就是裸名字真正会跑到的那个 exe。
#[cfg(windows)]
fn resolve_exe(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() {
        return Some(p.to_path_buf());
    }
    let mut cmd = Command::new("where");
    cmd.arg(path);
    hide_console(&mut cmd, true);
    cmd.output().ok().and_then(|out| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|l| PathBuf::from(l.trim()))
            .filter(|p| p.exists())
    })
}

#[cfg(not(windows))]
fn resolve_exe(_path: &str) -> Option<PathBuf> {
    None
}

/// 这些子进程有没有活跃的网络连接（ESTABLISHED 且对端不是本机回环）。
/// 用来挡住"误杀正在被直连使用的程序"——Extendo 只认自己的客户端，
/// 看不见像笔记本直连 Sunshine 这种客户端。
#[cfg(windows)]
fn any_active(children: &[Launched]) -> bool {
    children
        .iter()
        .any(|l| pid_has_established(l.child.id()))
}

#[cfg(not(windows))]
fn any_active(_children: &[Launched]) -> bool {
    false
}

#[cfg(windows)]
fn pid_has_established(pid: u32) -> bool {
    let mut cmd = Command::new("netstat");
    cmd.args(["-ano", "-p", "TCP"]);
    hide_console(&mut cmd, true);
    let out = match cmd.output() {
        Ok(o) => o,
        Err(_) => return false, // 查不到就当没有，别因为工具失败一直不关。
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // TCP  <本地>  <远程>  <状态>  <pid>
        if cols.len() >= 5
            && cols[0].eq_ignore_ascii_case("TCP")
            && cols[3].eq_ignore_ascii_case("ESTABLISHED")
            && cols[4].parse::<u32>() == Ok(pid)
        {
            let remote = cols[2];
            let loopback = remote.starts_with("127.0.0.1") || remote.starts_with("[::1]");
            if !loopback {
                return true;
            }
        }
    }
    false
}

/// 清掉已经自己退出的进程，免得列表越积越长。
fn prune_exited(children: &mut Vec<Launched>) {
    children.retain_mut(|l| l.child.try_wait().is_ok_and(|s| s.is_none()));
}

/// 关掉所有由本功能拉起的进程。`taskkill /T` 连子进程一起（.bat 起的
/// sunshine.exe 也能收掉），`kill` 只作兜底。
fn close_all(shared: &Arc<Shared>, children: &mut Vec<Launched>) {
    for mut l in children.drain(..) {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("taskkill");
            cmd.args(["/PID", &l.child.id().to_string(), "/T", "/F"]);
            hide_console(&mut cmd, true);
            let ok = cmd
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !ok {
                let _ = l.child.kill();
            }
        }
        #[cfg(not(windows))]
        let _ = l.child.kill();
        let _ = l.child.wait();
        log::info!("autostart: 已关闭 {}", l.path);
    }
    shared.changed();
}
