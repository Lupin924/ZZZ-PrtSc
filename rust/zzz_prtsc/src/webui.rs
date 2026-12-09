//! WebView2(tao + wry) 前端外壳：
//! 主窗口（现代深色卡片 UI）+ 桌面小组件（透明置顶挂件），共用同一套后端逻辑。
//! 全部状态更新通过 `window.__apply(state)` 推给前端；前端交互通过 IPC 回传 JSON。

use crate::capture::{self, CaptureCommand, CaptureEvent};
use crate::gamepad::{GamepadEvent, GamepadManager};
use crate::hotkey::{HotkeyEvent, HotkeyManager};
use crate::log;
use crate::settings::Settings;
use crate::tray::{TrayEvent, TrayManager};

use serde_json::{json, Value};
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{Icon, Window, WindowBuilder};
use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
use wry::{WebView, WebViewBuilder};

const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
const SM_CXVIRTUALSCREEN: i32 = 78;
const SM_CYVIRTUALSCREEN: i32 = 79;
// 主界面宽度：从 356 继续压到 300（配合 CSS 内边距收紧）
const MAIN_W: f64 = 260.0;
const MAIN_H: f64 = 262.0;

const HOTKEY_OPTIONS: &[(&str, u32)] = &[
    ("PrintScreen", 0x2C),
    ("F9", 0x78),
    ("F10", 0x79),
    ("F11", 0x7A),
    ("F12", 0x7B),
    ("Pause", 0x13),
    ("ScrollLock", 0x91),
    ("~ `", 0xC0),
];

// 钉在桌面时：WS_EX_TOOLWINDOW 让窗口从任务栏与 Alt+Tab 里消失（tao 内部会处理样式重建）
fn set_taskbar_hidden(window: &Window, hidden: bool) {
    if let Err(e) = window.set_skip_taskbar(hidden) {
        log::warn(&format!("任务栏显隐切换失败: {e}"));
    }
}

#[repr(C)]
struct DwmBlurBehind {
    flags: u32,
    enable: i32,
    region: isize,
    transition_on_maximized: i32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[link(name = "dwmapi")]
extern "system" {
    fn DwmEnableBlurBehindWindow(hwnd: isize, data: *const DwmBlurBehind) -> i32;
    /// 把整个客户区都当「玻璃边框」延伸出去 —— Win10/11 上让 WebView2 底下的窗口透出桌面的官方通道
    fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const Rect) -> i32;
}

// ---- SetWindowCompositionAttribute：Win10/11 上的整窗模糊/透明度通道 ----
#[repr(C)]
struct AccentPolicy {
    accent_state: i32,
    accent_flags: i32,
    gradient_color: u32,
    animation_id: i32,
}

#[repr(C)]
struct WinCompositionAttribData {
    attrib: i32,
    data: *mut c_void,
    size: usize,
}

#[link(name = "user32")]
extern "system" {
    fn SetWindowCompositionAttribute(hwnd: isize, data: *mut WinCompositionAttribData) -> i32;
    fn EnumChildWindows(
        hwnd: isize,
        cb: Option<unsafe extern "system" fn(isize, isize) -> i32>,
        lparam: isize,
    ) -> i32;
    fn GetClassNameW(hwnd: isize, buf: *mut u16, max: i32) -> i32;
}

/// 兜底：wry 内部的 `set_background_color(controller, (0,0,0,0))` 在某些 WebView2 运行时版本上
/// 会因为 `ICoreWebView2Controller2` cast 失败而被静默跳过（错误被 `?` 吞掉），
/// 结果就是 WebView2 内嵌浏览器保留白色默认背景 —— 这正是「窗口什么都配好了却不透明」的根因。
///
/// 这里不重复造轮子：直接给进程注入一个 **覆盖默认背景色的环境变量**，
/// WebView2 在创建 controller 时会读取它（官方支持的路径，优先级高于 API 调用，
/// 且天然规避「创建瞬间白闪」问题）。必须在任何 WebView 创建之前调用。
fn force_transparent_webview_bg() {
    // WEBVIEW2_DEFAULT_BACKGROUND_COLOR 格式：AARRGGBB，8 位十六进制。
    // 00 00 00 00 = 全透明（alpha=0）。不足 8 位会被当成前置 00。
    std::env::set_var("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "00000000");
    log::info("已设置 WEBVIEW2_DEFAULT_BACKGROUND_COLOR=00000000（强制 WebView2 全透明底）");
}

/// 用 COM 直接给 WebView2 controller 设透明背景（二次保险，失败不致命）。
/// 通过 EnumChildWindows 找 WebView2 的宿主子窗口，再从 HWND 取 controller 拿不到，
/// 所以这里走另一条等效路径：给子窗口设置分层+透明样式已无意义（WebView2 自绘），
/// 真正生效的是上面的环境变量。本函数只做一次诊断日志。
fn log_webview_children(parent: isize) {
    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
    unsafe extern "system" fn cb(hwnd: isize, _lp: isize) -> i32 {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, buf.as_mut_ptr(), 128);
        if n > 0 {
            let s = String::from_utf16_lossy(&buf[..n as usize]);
            if s.contains("Chrome") || s.contains("WebView") || s.contains("msedge") {
                log::info(&format!("WebView2 子窗口: {s} hwnd={hwnd}"));
            }
        }
        1
    }
    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
    unsafe {
        EnumChildWindows(parent, Some(cb), 0);
    }
}

const ACCENT_ENABLE_BLURBEHIND: i32 = 3;
/// 纯透明渐变：整窗只透出桌面、不加系统磨砂（页面自己画玻璃色）
const ACCENT_ENABLE_TRANSPARENTGRADIENT: i32 = 2;
const WCA_ACCENT_POLICY: i32 = 19;

/// 上次检测到的 Composition 是否真正生效（用于决定是否要靠 DWM 兜底）
static COMPOSITION_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 整窗透明。三条通道叠加，按兼容性排列，哪条在您的系统上生效就用哪条：
/// 1. DwmExtendFrameIntoClientArea(-1 边距)：官方「玻璃整窗延伸」，Appx/沙箱下最稳，
///    配合 WebView2 的 DefaultBackgroundColor=(0,0,0,0) 就能透出桌面。
/// 2. DwmEnableBlurBehindWindow(空区域)：老系统兜底。
/// 3. SetWindowCompositionAttribute(纯透明渐变)：非 Appx 桌面版主用通道。
///    全部幂等、免费（只是一次 DWM 属性设置），不会增加常驻 CPU/GPU 开销。
fn apply_transparency(window: &Window) {
    let hwnd = window.hwnd();
    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
    unsafe {
        // 1) 官方整窗玻璃延伸（-1 表示四边都延伸整窗）
        let m = Rect {
            left: -1,
            top: -1,
            right: -1,
            bottom: -1,
        };
        DwmExtendFrameIntoClientArea(hwnd, &m);

        // 2) 空区域 blur-behind（整窗）
        let bb = DwmBlurBehind {
            flags: 0x0000_0001, // DWM_BB_ENABLE
            enable: 1,
            region: 0,
            transition_on_maximized: 0,
        };
        DwmEnableBlurBehindWindow(hwnd, &bb);

        // 3) Composition 纯透明（Appx 下常被拒，返回 0；不影响 1/2）
        let mut policy = AccentPolicy {
            accent_state: ACCENT_ENABLE_TRANSPARENTGRADIENT,
            accent_flags: 0,
            gradient_color: 0x0000_0000,
            animation_id: 0,
        };
        let mut data = WinCompositionAttribData {
            attrib: WCA_ACCENT_POLICY,
            data: &mut policy as *mut AccentPolicy as *mut c_void,
            size: std::mem::size_of::<AccentPolicy>(),
        };
        let ok = SetWindowCompositionAttribute(hwnd, &mut data);
        if ok == 0 {
            let mut bp = AccentPolicy {
                accent_state: ACCENT_ENABLE_BLURBEHIND,
                accent_flags: 0,
                gradient_color: 0x0100_0000,
                animation_id: 0,
            };
            let mut bd = WinCompositionAttribData {
                attrib: WCA_ACCENT_POLICY,
                data: &mut bp as *mut AccentPolicy as *mut c_void,
                size: std::mem::size_of::<AccentPolicy>(),
            };
            let ok2 = SetWindowCompositionAttribute(hwnd, &mut bd);
            COMPOSITION_OK.store(ok2 != 0, std::sync::atomic::Ordering::Relaxed);
        } else {
            COMPOSITION_OK.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Burst,
    Replay,
}

impl Mode {
    fn as_u8(self) -> u8 {
        match self {
            Mode::Normal => 0,
            Mode::Burst => 1,
            Mode::Replay => 2,
        }
    }
}

struct IpcMsg {
    raw: String,
}

struct App {
    settings: Arc<RwLock<Settings>>,
    hotkey: HotkeyManager,
    gamepad: GamepadManager,
    tray: Option<TrayManager>,
    hotkey_rx: Receiver<HotkeyEvent>,
    gamepad_rx: Receiver<GamepadEvent>,
    capture_rx: Receiver<CaptureEvent>,
    tray_rx: Receiver<TrayEvent>,
    tray_tx: Sender<TrayEvent>,
    capture_tx: Sender<CaptureCommand>,
    _capture_handle: Option<JoinHandle<()>>,
    ipc_rx: Receiver<IpcMsg>,

    main_window: Window,
    main_webview: WebView,

    mode: Mode,
    replay_active: bool,
    /// 回放缓存实测状态：(已缓存毫秒, 目标毫秒, 实测帧率)。
    /// None = 未缓存或刚归零；target==0 时也表示停止。
    cache_stat: Option<(u32, u32, f32)>,
    /// 当前回放用的编码管线（NVENC / QSV / x264…），兼容模式为 None
    cache_enc: Option<String>,
    pinned: bool,
    status: String,
    /// 主界面「简易日志」区：最近若干条事件（时间 + 文案），替代托盘气泡通知
    log_lines: Vec<String>,
    last_shot: String,
    /// 识别到的手柄型号（空 = 未检测到）
    pad_name: String,
    progress: Option<(u32, u32)>,
    dirty: bool,
    shown: bool,
    start: Instant,
    quitting: bool,
    shutdown_done: bool,
    /// 收到退出请求的时刻：先让事件循环真正退出并销毁 WebView，再由主线程直接结束进程。
    /// 原因见 wry #1762 / tauri #16609：在事件循环回调里拆 WebView 或 join 后台线程会死锁，
    /// 表现为窗口「未响应」。
    quit_at: Option<Instant>,
}

impl App {
    fn is_active(&self) -> bool {
        if self.mode == Mode::Replay {
            self.replay_active
        } else {
            true
        }
    }

    fn basename(p: &str) -> String {
        p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
    }

    /// 往主界面日志区追加一行（时间 + 文案），最多保留 80 条。
    /// 只进界面，不写文件日志（文件日志仍由各事件自行 log::info，避免重复）。
    fn add_log(&mut self, msg: impl Into<String>) {
        let c = crate::log::now_local();
        self.log_lines.push(format!(
            "{:02}:{:02}:{:02} {}",
            c.hh,
            c.mm,
            c.ss,
            msg.into()
        ));
        if self.log_lines.len() > 80 {
            let drop = self.log_lines.len() - 80;
            self.log_lines.drain(0..drop);
        }
        self.dirty = true;
    }

    fn trigger(&mut self, source: &str) {
        match self.mode {
            Mode::Normal => {
                let _ = self.capture_tx.send(CaptureCommand::Screenshot);
                self.status = format!("截图中…（{source}）");
            }
            Mode::Burst => {
                let _ = self.capture_tx.send(CaptureCommand::Burst);
                self.status = format!("连拍中…（{source}）");
            }
            Mode::Replay => {
                if self.replay_active {
                    let _ = self.capture_tx.send(CaptureCommand::SaveReplay);
                    self.status = format!("正在保存回放…（{source}）");
                } else {
                    // 触发键/托盘直接按：顺手开始缓存，再按一次即保存最近 N 秒
                    self.start_replay_cache();
                    self.status = "缓存已开始 · 再按一次保存最近几秒".into();
                }
            }
        }
        self.dirty = true;
    }

    // 回放缓存开关：切到回放模式后需手动开启缓存
    fn toggle_replay_cache(&mut self) {
        if self.replay_active {
            self.stop_replay_cache();
        } else {
            self.start_replay_cache();
        }
    }

    fn start_replay_cache(&mut self) {
        if !self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StartReplay);
            self.replay_active = true;
            self.cache_stat = None;
            self.cache_enc = None;
            self.status = "回放缓存中…".into();
            self.add_log("回放缓存已开始");
            self.dirty = true;
        }
    }

    fn stop_replay_cache(&mut self) {
        if self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StopReplay);
            self.replay_active = false;
            self.cache_stat = None;
            self.cache_enc = None;
            self.status = "回放缓存已停止".into();
            self.add_log("回放缓存已停止");
            self.dirty = true;
        }
    }

    fn set_mode(&mut self, next: Mode) {
        if self.mode == next {
            return;
        }
        // 离开回放：停止缓存
        if self.mode == Mode::Replay && self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StopReplay);
            self.replay_active = false;
        }
        self.cache_stat = None;
        self.cache_enc = None;
        self.mode = next;
        // 状态行要短：只报「当前能做什么」，长提示交给 tooltip
        self.status = match next {
            Mode::Replay => "点击开始缓存".into(),
            Mode::Burst => "就绪".into(),
            Mode::Normal => "就绪".into(),
        };
        let label = match next {
            Mode::Replay => "即时回放",
            Mode::Burst => "连拍",
            Mode::Normal => "普通截图",
        };
        self.add_log(format!("切换到{label}模式"));
        self.dirty = true;
    }

    // 钉住桌面：置顶常驻 + 从任务栏/Alt+Tab 消失 + 锁定拖动、禁用最小化与关闭
    fn toggle_pin(&mut self) {
        self.pinned = !self.pinned;
        let on = self.pinned;
        self.main_window.set_always_on_top(on);
        set_taskbar_hidden(&self.main_window, on);
        self.status = if on {
            "已钉在桌面 · 任务栏已隐藏，最小化/关闭已禁用".into()
        } else {
            "已取消钉住".into()
        };
        self.dirty = true;
    }

    fn on_main_close(&mut self) {
        let minimize = self
            .settings
            .read()
            .map(|s| s.minimize_to_tray)
            .unwrap_or(true);
        if minimize {
            self.main_window.set_visible(false);
            self.status = "已最小化到托盘 · 托盘双击恢复".into();
            self.dirty = true;
        } else {
            self.quit();
        }
    }

    fn quit(&mut self) {
        if self.quitting {
            return;
        }
        // 退出前记住界面状态，下次启动原样恢复
        self.persist_ui_state();
        self.quitting = true;
        self.quit_at = Some(Instant::now());
        log::info("收到退出请求");
    }

    /// 保存「窗口位置 + 模式 + 钉住状态」到 settings.json
    fn persist_ui_state(&self) {
        let pos = self.main_window.outer_position().ok();
        if let Ok(mut s) = self.settings.write() {
            if let Some(p) = pos {
                s.window_x = Some(p.x);
                s.window_y = Some(p.y);
            }
            s.last_mode = self.mode.as_u8();
            s.last_pinned = self.pinned;
            s.save();
        }
        log::info(&format!(
            "已保存界面状态: 位置={:?} 模式={} 钉住={}",
            pos.map(|p| (p.x, p.y)),
            self.mode.as_u8(),
            self.pinned
        ));
    }

    /// 退出收尾：必须在事件循环彻底退出、WebView2 已销毁之后才调用。
    /// 这里只做「能立刻做完」的清理（停掉钩子线程、移除托盘图标），
    /// 不 join 任何可能卡住的线程；最后由调用方直接结束进程。
    fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        // 兜底再存一次（托盘退出等未走 quit() 的路径）
        self.persist_ui_state();
        if self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StopReplay);
        }
        // 用带超时的方式停：绝不让退出流程被卡在 join 上
        self.hotkey.shutdown(Duration::from_millis(300));
        self.gamepad.stop();
        self.tray.take();
        log::info("已退出");
    }

    fn apply_setting(&mut self, k: &str, v: &Value) {
        let mut hotkey_changed = false;
        let mut status_msg: Option<String> = None;
        {
            let mut s = match self.settings.write() {
                Ok(g) => g,
                Err(_) => return,
            };
            match k {
                "auto_start" => {
                    if let Some(x) = v.as_bool() {
                        s.auto_start = x;
                        if !crate::autostart::apply(x) {
                            status_msg = Some("开机自启设置失败（写注册表被拒）".into());
                        }
                    }
                }
                "save_root" => {
                    if let Some(x) = v.as_str() {
                        let p = x.trim();
                        if !p.is_empty() {
                            match std::fs::create_dir_all(p) {
                                Ok(_) => {
                                    s.save_root = p.to_string();
                                    status_msg = Some(format!("保存位置：{p}"));
                                }
                                Err(e) => {
                                    status_msg = Some(format!("保存位置不可用：{e}"));
                                }
                            }
                        }
                    }
                }
                "hotkey_vk" => {
                    if let Some(x) = v.as_u64() {
                        s.hotkey_vk = x as u32;
                        hotkey_changed = true;
                    }
                }
                "gamepad_button" => {
                    if let Some(x) = v.as_u64() {
                        s.gamepad_button = x as u32;
                    }
                }
                "burst_duration" => {
                    if let Some(x) = v.as_f64() {
                        s.burst_duration = (x as f32).clamp(3.0, 10.0).round();
                    }
                }
                "burst_fps" => {
                    if let Some(x) = v.as_u64() {
                        s.burst_fps = (x as u32).clamp(3, 10);
                    }
                }
                "burst_folder" => {
                    // 旧配置兼容：忽略单独的子目录设置（现在由 save_root 派生）
                }
                "replay_seconds" => {
                    if let Some(x) = v.as_f64() {
                        let c = (x as f32).clamp(3.0, 15.0);
                        s.replay_seconds = ((c / 3.0).round() * 3.0).clamp(3.0, 15.0);
                    }
                }
                "replay_fps" => {
                    if let Some(x) = v.as_u64() {
                        // 只保留 30 / 60 两档，与界面下拉一致
                        s.replay_fps = if x <= 45 { 30 } else { 60 };
                    }
                }
                "replay_folder" => {
                    // 旧配置兼容：忽略（由 save_root 派生）
                }
                "replay_max_height" => {
                    if let Some(x) = v.as_u64() {
                        // 只保留 原画(0) / 1080 / 720 三档，与界面下拉一致
                        s.replay_max_height = match x as u32 {
                            0 => 0,
                            h if h <= 900 => 720,
                            _ => 1080,
                        };
                    }
                }
                "minimize_to_tray" => {
                    if let Some(x) = v.as_bool() {
                        s.minimize_to_tray = x;
                    }
                }
                _ => {}
            }
            s.save();
        }
        if let Some(m) = status_msg {
            self.status = m.clone();
            self.add_log(m);
        }
        if hotkey_changed {
            let vk = self.settings.read().map(|s| s.hotkey_vk).unwrap_or(0x2C);
            self.hotkey.update(vk, true);
            self.add_log(format!("热键已更新 (VK=0x{vk:02X})"));
        }
        self.dirty = true;
    }

    /// 打开目录。主界面的「打开目录」按钮不传 path 时，
    /// 按**当前模式**自动选对应目录：
    ///   普通截图 → 根目录；连拍 → 根目录\Burst；回放 → 根目录\Replay
    fn open_folder(&self, path: Option<&str>) {
        let folder = match path {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ => self
                .settings
                .read()
                .map(|s| match self.mode {
                    Mode::Burst => s.burst_folder(),
                    Mode::Replay => s.replay_folder(),
                    Mode::Normal => s.screenshot_folder(),
                })
                .unwrap_or_default(),
        };
        if folder.is_empty() {
            return;
        }
        // 不存在则创建（三种模式的子目录由这里按需建立）
        let _ = std::fs::create_dir_all(&folder);
        let target = std::path::Path::new(&folder);
        if target.exists() {
            let _ = std::process::Command::new("explorer").arg(&folder).spawn();
        } else {
            log::warn(&format!("目录无法创建或不存在: {folder}"));
        }
    }

    /// 弹出系统「选择文件夹」对话框；返回用户所选路径（取消返回 None）。
    /// 与原 Python 版 `filedialog.askdirectory` 等价。
    fn pick_folder(&self, current: Option<&str>) -> Option<String> {
        #[repr(C)]
        struct BrowseInfoW {
            hwnd_owner: isize,
            pidl_root: *const u8,
            psz_display_name: *mut u16,
            lpsz_title: *const u16,
            ul_flags: u32,
            lpfn: Option<unsafe extern "system" fn(isize, usize, isize, isize) -> i32>,
            l_param: isize,
            i_image: i32,
        }
        #[link(name = "shell32")]
        extern "system" {
            fn SHBrowseForFolderW(bi: *const BrowseInfoW) -> *const u8;
            fn SHGetPathFromIDListW(pidl: *const u8, psz: *mut u16) -> i32;
        }
        #[link(name = "ole32")]
        extern "system" {
            fn CoTaskMemFree(p: *mut std::ffi::c_void);
        }

        const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
        const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;
        const BIF_EDITBOX: u32 = 0x0000_0010;

        let title: Vec<u16> = "选择保存目录\0".encode_utf16().collect();
        let mut display = [0u16; 512];
        let bi = BrowseInfoW {
            hwnd_owner: self.main_window.hwnd(),
            pidl_root: std::ptr::null(),
            psz_display_name: display.as_mut_ptr(),
            lpsz_title: title.as_ptr(),
            ul_flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX,
            lpfn: None,
            l_param: 0,
            i_image: 0,
        };
        // 初始目录：用 pidl_root 不好设，改靠 EDITBOX 让用户粘贴；此处保持系统默认
        let _ = current;
        // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
        unsafe {
            let pidl = SHBrowseForFolderW(&bi);
            if pidl.is_null() {
                return None; // 用户取消
            }
            let mut buf = [0u16; 1024];
            let ok = SHGetPathFromIDListW(pidl, buf.as_mut_ptr());
            CoTaskMemFree(pidl as *mut std::ffi::c_void);
            if ok == 0 {
                return None;
            }
            let mut len = 0;
            while len < buf.len() && buf[len] != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(&buf[..len]);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    }

    fn handle_ipc(&mut self, raw: &str) {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                log::warn(&format!("IPC JSON 解析失败: {e} | {raw}"));
                return;
            }
        };
        let t = v.get("t").and_then(|x| x.as_str()).unwrap_or("");
        log::info(&format!("IPC: {t}"));
        match t {
            "ready" => {
                // 页面脚本就绪：先渲染首帧、再显示窗口，避免开窗瞬间白屏/阻滞
                self.dirty = true;
                // 启动即主动探测一次手柄（不等用户点灯）
                self.gamepad.request_rescan();
                if !self.shown {
                    self.push_state();
                    self.dirty = false;
                    self.main_window.set_visible(true);
                    self.main_window.set_focus();
                    // 恢复「钉在桌面」：置顶 + 隐藏任务栏
                    if self.pinned {
                        self.main_window.set_always_on_top(true);
                        set_taskbar_hidden(&self.main_window, true);
                    }
                    self.shown = true;
                    log::info(&format!(
                        "启动: 窗口显示 {}ms · WinComposition 透明={}",
                        self.start.elapsed().as_millis(),
                        COMPOSITION_OK.load(std::sync::atomic::Ordering::Relaxed)
                    ));
                }
            }
            "trigger" => self.trigger("触发键"),
            "toggle_cache" => self.toggle_replay_cache(),
            "start_cache" => self.start_replay_cache(),
            "stop_cache" => self.stop_replay_cache(),
            "save_replay" => self.trigger("按钮"),
            "set_mode" => {
                let m = v.get("m").and_then(|x| x.as_u64()).unwrap_or(0);
                self.set_mode(match m {
                    1 => Mode::Burst,
                    2 => Mode::Replay,
                    _ => Mode::Normal,
                });
            }
            "toggle_pin" => self.toggle_pin(),
            "rescan_pad" => {
                self.gamepad.request_rescan();
                self.status = "正在重新检测手柄…".into();
                self.dirty = true;
            }
            "set" => {
                let k = v.get("k").and_then(|x| x.as_str()).unwrap_or("");
                if let Some(val) = v.get("v") {
                    self.apply_setting(k, val);
                }
            }
            "open_folder" => {
                let p = v.get("p").and_then(|x| x.as_str());
                self.open_folder(p);
            }
            "pick_folder" => {
                // 弹系统目录选择框，选中后写回对应设置并通知前端
                let key = v.get("k").and_then(|x| x.as_str()).unwrap_or("");
                let cur = v.get("cur").and_then(|x| x.as_str());
                if let Some(picked) = self.pick_folder(cur) {
                    self.apply_setting(key, &Value::String(picked));
                }
            }
            "quit" => self.quit(),
            "winmin" => {
                // 最小化 = 收到托盘，不占任务栏
                if self.pinned {
                    self.status = "已钉在桌面 · 最小化已禁用（先取消钉住）".into();
                    self.dirty = true;
                } else {
                    self.main_window.set_visible(false);
                    self.status = "已最小化到托盘 · 托盘图标单击恢复".into();
                    self.dirty = true;
                }
            }
            "winclose" => {
                // 关闭 = 真退出（前端已做过二次确认）
                if self.pinned {
                    self.status = "已钉在桌面 · 关闭已禁用（先取消钉住）".into();
                    self.dirty = true;
                } else {
                    self.quit();
                }
            }
            "win_h" => {
                if let Some(h) = v.get("h").and_then(|x| x.as_f64()) {
                    // 上限放到屏幕高度以内即可，不再是 1000：
                    // 设置面板全展开时内容高度会超过 1000，被截断就会挤压重叠。
                    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
                    let max_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600) as f64 - 80.0;
                    let h = h.clamp(190.0, max_h);
                    self.main_window.set_inner_size(LogicalSize::new(MAIN_W, h));
                }
            }
            "drag" if !self.pinned => {
                let _ = self.main_window.drag_window();
            }
            _ => {}
        }
    }

    fn pump(&mut self) {
        // 透明通道已改用 SetWindowCompositionAttribute（见 apply_transparency）。
        // 首次显示后再补铺一次，覆盖 tao 在显示时可能重置的样式。

        // IPC
        let mut ipc: Vec<IpcMsg> = Vec::new();
        while let Ok(m) = self.ipc_rx.try_recv() {
            ipc.push(m);
        }
        for m in ipc {
            self.handle_ipc(&m.raw);
        }

        // 热键
        let mut hks: Vec<&'static str> = Vec::new();
        while let Ok(HotkeyEvent::Screenshot { source }) = self.hotkey_rx.try_recv() {
            hks.push(source);
        }
        for _ in hks {
            self.trigger("热键");
        }
        // 手柄
        let mut gp = 0;
        while let Ok(e) = self.gamepad_rx.try_recv() {
            match e {
                GamepadEvent::Screenshot => gp += 1,
                GamepadEvent::Connected(name) => {
                    // 名字只记日志，界面只显示图标（避免 GBK 设备名乱码）
                    log::info(&format!("手柄已识别: {name}"));
                    self.pad_name = "on".to_string();
                    self.add_log("手柄已连接");
                    self.dirty = true;
                }
                GamepadEvent::Disconnected => {
                    log::info("手柄已断开");
                    self.pad_name.clear();
                    self.add_log("手柄已断开");
                    self.dirty = true;
                }
                GamepadEvent::RescanDone => {
                    if self.pad_name.is_empty() {
                        self.status = "已重新检测：未找到手柄（确认已连接）".into();
                    } else {
                        self.status = "已重新检测：手柄已连接".into();
                    }
                    self.dirty = true;
                }
            }
        }
        for _ in 0..gp {
            self.trigger("手柄");
        }

        // 截图事件
        let mut evs: Vec<CaptureEvent> = Vec::new();
        while let Ok(e) = self.capture_rx.try_recv() {
            evs.push(e);
        }
        for e in evs {
            match e {
                CaptureEvent::Done { kind, detail } => {
                    let short = Self::basename(&detail);
                    let msg = match kind {
                        "截图" => {
                            self.last_shot = detail.clone();
                            self.progress = None;
                            format!("已保存 · {short}")
                        }
                        "连拍" => {
                            self.progress = None;
                            format!("连拍完成 · {detail}")
                        }
                        "回放缓存" | "回放录制" => detail.clone(),
                        "即时回放" => {
                            self.last_shot = detail.clone();
                            self.progress = None;
                            format!("回放已保存 · {short}")
                        }
                        _ => format!("{kind} · {short}"),
                    };
                    self.status = msg.clone();
                    log::info(&format!("{kind}: {detail}"));
                    self.add_log(msg);
                }
                CaptureEvent::Progress { current, total } => {
                    self.progress = Some((current, total));
                    self.status = format!("连拍 {current}/{total}");
                }
                CaptureEvent::Status(msg) => {
                    self.status = msg;
                }
                CaptureEvent::ReplayState {
                    buffered_ms,
                    target_ms,
                    fps,
                    label,
                } => {
                    // target_ms == 0 是「停止/归零」信号：编码器 tick 失败或用户停止时发来，
                    // 此时必须把 replay_active 置回 false，否则 UI 会一直显示「缓存中」
                    if target_ms == 0 && self.replay_active {
                        self.replay_active = false;
                        self.add_log("回放缓存已停止");
                    }
                    // target_ms == 0 不参与帧率展示
                    self.cache_stat = if target_ms == 0 {
                        None
                    } else {
                        Some((buffered_ms, target_ms, fps))
                    };
                    self.cache_enc = if target_ms == 0 || label.is_empty() {
                        None
                    } else {
                        Some(label)
                    };
                }
                CaptureEvent::Error(e) => {
                    let m = format!("错误：{e}");
                    self.status = m.clone();
                    log::error(&e);
                    self.add_log(m);
                }
            }
            self.dirty = true;
        }

        // 托盘
        if let Some(tray) = &self.tray {
            tray.poll(&self.tray_tx);
        }
        let mut tev: Vec<TrayEvent> = Vec::new();
        while let Ok(e) = self.tray_rx.try_recv() {
            tev.push(e);
        }
        for e in tev {
            match e {
                TrayEvent::Show => {
                    self.main_window.set_visible(true);
                    self.main_window.set_focus();
                    self.dirty = true;
                }
                TrayEvent::Screenshot => self.trigger("托盘"),
                TrayEvent::BurstMode => self.set_mode(Mode::Burst),
                TrayEvent::ReplayMode => self.set_mode(Mode::Replay),
                TrayEvent::ToggleWidget => self.toggle_pin(),
                TrayEvent::Quit => self.quit(),
            }
        }
    }

    fn state_json(&self) -> String {
        let s = self.settings.read().map(|x| x.clone()).unwrap_or_default();
        let progress = match self.progress {
            Some((c, t)) => json!([c, t]),
            None => Value::Null,
        };
        let hotkeys: Vec<Value> = HOTKEY_OPTIONS
            .iter()
            .map(|(n, vk)| json!({ "name": n, "vk": vk }))
            .collect();
        // 缓存进度：已缓存 / 目标（毫秒）+ 实测帧率；未缓存为 null
        let cache = match self.cache_stat {
            Some((buffered, target, fps)) if target > 0 => json!([buffered, target, fps]),
            _ => Value::Null,
        };
        json!({
            "running": self.is_active(),
            "replayActive": self.replay_active,
            "cache": cache,
            "cacheEnc": self.cache_enc,
            "mode": self.mode.as_u8(),
            "status": self.status,
            "logs": self.log_lines,
            "lastShot": Self::basename(&self.last_shot),
            "progress": progress,
            "pinned": self.pinned,
            "pad": self.pad_name,
            "padConnected": !self.pad_name.is_empty(),
            "hotkeys": hotkeys,
            "settings": {
                "save_root": s.save_root,
                // 三个派生目录（只读展示用，前端不再可编辑）
                "screenshot_folder": s.screenshot_folder(),
                "burst_folder": s.burst_folder(),
                "replay_folder": s.replay_folder(),
                "hotkey_vk": s.hotkey_vk,
                "gamepad_button": s.gamepad_button,
                "burst_duration": s.burst_duration as f64,
                "burst_fps": s.burst_fps,
                "replay_seconds": s.replay_seconds as f64,
                "replay_fps": s.replay_fps,
                "replay_max_height": s.replay_max_height,
                "minimize_to_tray": s.minimize_to_tray,
                "auto_start": s.auto_start,
            },
        })
        .to_string()
    }

    fn push_state(&self) {
        let js = format!("window.__apply && window.__apply({});", self.state_json());
        let _ = self.main_webview.evaluate_script(&js);
    }

    fn poll_interval(&self) -> Duration {
        if self.replay_active || self.progress.is_some() {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(60)
        }
    }
}

fn main_html() -> String {
    include_str!("ui/main.html")
        .replace(
            "__ICON_B64__",
            include_str!("../assets/icon_b64.txt").trim(),
        )
        .replace("/*__CSS__*/", include_str!("ui/main.css"))
        .replace("/*__JS__*/", include_str!("ui/main.js"))
}

pub fn run() -> Result<(), String> {
    let boot = Instant::now();
    // 必须在任何 WebView2 创建之前设置：这是全透明的关键一环
    force_transparent_webview_bg();
    // 若开启了自启动，每次启动校正一次注册表路径（防止移动了 exe 后失效）
    {
        let s = Settings::load();
        if s.auto_start {
            crate::autostart::apply(true);
        }
    }
    let event_loop = EventLoop::new();

    let settings = Arc::new(RwLock::new(Settings::load()));
    let snap = settings.read().map(|s| s.clone()).unwrap_or_default();

    // 恢复上次退出时的模式与钉住状态
    let restore_mode = match snap.last_mode {
        1 => Mode::Burst,
        2 => Mode::Replay,
        _ => Mode::Normal,
    };
    let restore_pinned = snap.last_pinned;

    let (hotkey_tx, hotkey_rx) = mpsc::channel();
    let (gamepad_tx, gamepad_rx) = mpsc::channel();
    let (tray_tx, tray_rx) = mpsc::channel();

    let hotkey = HotkeyManager::new(hotkey_tx);
    hotkey.start(snap.hotkey_vk, true);
    let debounce = hotkey.debounce();
    let mut gamepad = GamepadManager::new(gamepad_tx, snap.gamepad_enabled, debounce);
    gamepad.start();

    let (capture_tx, capture_rx, capture_handle) = capture::spawn(settings.clone());

    let tray = match TrayManager::new() {
        Ok(t) => Some(t),
        Err(e) => {
            log::warn(&format!("托盘初始化失败: {e}"));
            None
        }
    };

    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800) as f64;

    // 应用图标（运行期窗口图标；文件图标由 build.rs 编进 exe）
    let app_icon = image::load_from_memory(include_bytes!("../assets/app.png"))
        .ok()
        .and_then(|im| {
            let im = im.to_rgba8();
            let (w, h) = im.dimensions();
            Icon::from_rgba(im.into_raw(), w, h).ok()
        });

    // 窗口位置：优先用上次保存的，其次默认右上角
    // 校验保存位置仍在屏幕范围内（防止换了显示器后窗口跑到屏幕外）
    // 窗口位置：优先用上次保存的，其次默认右上角。
    // 校验必须用「虚拟桌面总范围」（多显示器），不能用主屏宽度，
    // 否则副屏上的坐标会被误判为越界而回退到默认位置。
    // SAFETY: Win32 窗口/DWM FFI：句柄来自有效的 tao 窗口，结构体按 ABI 布局构造
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let (win_x, win_y) = match (snap.window_x, snap.window_y) {
        // 只要窗口左上角落在虚拟桌面内、且至少留 80px 可见，就认为坐标有效
        (Some(x), Some(y))
            if x + (MAIN_W as i32) - 80 >= vx
                && x <= vx + vw - 80
                && y + 40 >= vy
                && y <= vy + vh - 40 =>
        {
            log::info(&format!("恢复窗口位置: ({x}, {y})"));
            (x as f64, y as f64)
        }
        _ => {
            log::info("无有效历史位置，使用默认右上角");
            (screen_w - MAIN_W - 40.0, 70.0)
        }
    };

    let main_window = WindowBuilder::new()
        .with_title("ZZZ 截图")
        .with_inner_size(LogicalSize::new(MAIN_W, MAIN_H))
        .with_resizable(false)
        .with_decorations(false)
        // 不透明深色面板：放弃窗口透明（WebView2 窗口化宿主架构上做不到真透明），
        // 窗口本身不绘制额外装饰（无圆角、无阴影），全部视觉由页面内绘制。
        .with_undecorated_shadow(false)
        .with_visible(false)
        .with_window_icon(app_icon)
        .with_position(PhysicalPosition::new(win_x, win_y))
        .build(&event_loop)
        .map_err(|e| format!("创建主窗口失败: {e}"))?;
    log::info(&format!(
        "启动: 主窗口创建 {}ms",
        boot.elapsed().as_millis()
    ));

    let (ipc_tx, ipc_rx) = mpsc::channel::<IpcMsg>();
    let tx_main = ipc_tx.clone();

    let main_webview = WebViewBuilder::new()
        .with_html(main_html())
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            let _ = tx_main.send(IpcMsg {
                raw: req.body().clone(),
            });
        })
        .build(&main_window)
        .map_err(|e| format!("创建主 WebView 失败: {e}"))?;
    log::info(&format!(
        "启动: WebView 创建 {}ms",
        boot.elapsed().as_millis()
    ));
    log_webview_children(main_window.hwnd());

    // WebView 建好后再做一遍：去掉 WS_CLIPCHILDREN + 重铺三层透明。
    // 顺序很重要 —— tao 在创建子窗口时可能重新加上该样式。

    let app = App {
        settings,
        hotkey,
        gamepad,
        tray,
        hotkey_rx,
        gamepad_rx,
        capture_rx,
        tray_rx,
        tray_tx,
        capture_tx,
        _capture_handle: Some(capture_handle),
        ipc_rx,
        main_window,
        main_webview,
        mode: restore_mode,
        replay_active: false,
        cache_stat: None,
        cache_enc: None,
        pinned: restore_pinned,
        status: "就绪".into(),
        log_lines: Vec::new(),
        last_shot: String::new(),
        pad_name: String::new(),
        progress: None,
        dirty: true,
        shown: false,
        start: boot,
        quitting: false,
        shutdown_done: false,
        quit_at: None,
    };

    let app = Rc::new(RefCell::new(app));
    let app_loop = app.clone();

    event_loop.run(move |event, _target, control_flow| {
        let mut a = app_loop.borrow_mut();

        match &event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } => {
                if *window_id == a.main_window.id() {
                    // 钉住桌面时忽略 WM_CLOSE（Alt+F4 / 系统菜单关闭同样失效）
                    if !a.pinned {
                        a.on_main_close();
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_),
                window_id,
                ..
            } => {
                // Resize 时不再重铺 blur-behind（见 apply_transparency 注释）。
                // 仅保持窗口可见性逻辑不受影响。
                let _ = window_id;
            }
            Event::LoopDestroyed => {
                // WebView2 已随窗口销毁，此时收尾最安全
                a.shutdown();
                // 兜底：事件循环已 Exit，若仍有后台线程卡住（钩子/托盘消息循环），
                // 不让进程陪葬。直接结束进程，退出体感立即。
                std::process::exit(0);
            }
            _ => {}
        }

        a.pump();
        if a.dirty {
            a.push_state();
            a.dirty = false;
        }

        // 若脚本迟迟未 ready，1.2s 兜底显示（正常 <0.5s）。兜底时也补推一次状态，
        // 保证即便 ready 事件丢了，界面也能拿到首帧数据而不是空壳/白屏。
        if !a.shown && a.start.elapsed() > std::time::Duration::from_millis(1200) {
            a.push_state();
            a.main_window.set_visible(true);
            apply_transparency(&a.main_window);
            a.main_window.set_focus();
            a.shown = true;
            log::info(&format!(
                "启动: 窗口显示(兜底) {}ms",
                a.start.elapsed().as_millis()
            ));
        }

        if a.quitting {
            *control_flow = ControlFlow::Exit;
        } else {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + a.poll_interval());
        }

        // 退出看门狗：LoopDestroyed 万一没被投递（WebView2 阻塞销毁时常见），
        // 3 秒后直接结束进程，保证「点退出 → 一定退得掉」。
        if let Some(t) = a.quit_at {
            if t.elapsed() > Duration::from_secs(3) {
                log::warn("退出看门狗触发：先收尾再强制结束进程");
                a.shutdown();
                std::process::exit(0);
            }
        }
    });
}
