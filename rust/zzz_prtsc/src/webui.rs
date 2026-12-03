//! WebView2(tao + wry) 前端外壳：
//! 主窗口（现代深色卡片 UI）+ 桌面小组件（透明置顶挂件），共用同一套后端逻辑。
//! 全部状态更新通过 `window.__apply(state)` 推给前端；前端交互通过 IPC 回传 JSON。

use crate::capture::{self, CaptureCommand, CaptureEvent};
use crate::gamepad::{GamepadEvent, GamepadManager};
use crate::hotkey::{HotkeyEvent, HotkeyManager};
use crate::settings::Settings;
use crate::tray::{TrayEvent, TrayManager};
use crate::log;

use serde_json::{json, Value};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::platform::windows::WindowBuilderExtWindows;
use tao::window::{Icon, Window, WindowBuilder};
use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;
use wry::{WebView, WebViewBuilder};

const SM_CXSCREEN: i32 = 0;
const MAIN_W: f64 = 356.0;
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

// 手柄按键选项：(显示名, XInput 按钮掩码, winmm 按钮位)
const GAMEPAD_OPTIONS: &[(&str, u32, u32)] = &[
    ("分享 / View", 0x0020, 8),
    ("A", 0x1000, 0),
    ("B", 0x2000, 1),
    ("X", 0x4000, 2),
    ("Y", 0x8000, 3),
    ("LB", 0x0100, 4),
    ("RB", 0x0200, 5),
    ("菜单 / Start", 0x0010, 7),
];

// 由保存的 XInput 掩码反查 (掩码, winmm 位)；未命中回退默认分享键
fn gamepad_bits(mask: u32) -> (u32, u32) {
    GAMEPAD_OPTIONS
        .iter()
        .find(|(_, m, _)| *m == mask)
        .map(|(_, m, b)| (*m, *b))
        .unwrap_or((0x0020, 8))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Burst,
    Replay,
}

impl Mode {
    fn title(self) -> &'static str {
        match self {
            Mode::Normal => "普通截图",
            Mode::Burst => "连拍模式",
            Mode::Replay => "即时回放",
        }
    }
    fn hint(self) -> &'static str {
        match self {
            Mode::Normal => "触发键保存一张主显示器截图",
            Mode::Burst => "触发键按设定张数/间隔连续抓拍",
            Mode::Replay => "触发键把最近几秒画面存成 MP4",
        }
    }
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
    pinned: bool,
    status: String,
    last_shot: String,
    progress: Option<(u32, u32)>,
    dirty: bool,
    shown: bool,
    start: Instant,
    quitting: bool,
    shutdown_done: bool,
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
                    self.status = "回放缓存未开启 · 先点开始缓存".into();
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
            self.status = "回放缓存中…".into();
            self.dirty = true;
        }
    }

    fn stop_replay_cache(&mut self) {
        if self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StopReplay);
            self.replay_active = false;
            self.status = "回放缓存已停止".into();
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
        self.mode = next;
        // 进入回放不自动缓存，等用户手动点开始
        self.status = match next {
            Mode::Replay => "回放 · 点击开始缓存".into(),
            _ => format!("{} · {}", next.title(), next.hint()),
        };
        self.dirty = true;
    }

    // 钉住桌面：锁定窗口不可拖动、置顶常驻；所有控件仍可点击
    fn toggle_pin(&mut self) {
        self.pinned = !self.pinned;
        let _ = self.main_window.set_always_on_top(self.pinned);
        self.status = if self.pinned {
            "已钉在桌面 · 窗口已锁定".into()
        } else {
            "已取消钉住".into()
        };
        self.dirty = true;
    }

    fn on_main_close(&mut self) {
        let minimize = self.settings.read().map(|s| s.minimize_to_tray).unwrap_or(true);
        if minimize {
            let _ = self.main_window.set_visible(false);
            self.status = "已最小化到托盘 · 托盘双击恢复".into();
            self.dirty = true;
        } else {
            self.quit();
        }
    }

    fn quit(&mut self) {
        self.quitting = true;
    }

    fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        if self.replay_active {
            let _ = self.capture_tx.send(CaptureCommand::StopReplay);
        }
        self.hotkey.stop();
        self.gamepad.stop();
        self.tray.take();
        log::info("已退出");
    }

    fn apply_setting(&mut self, k: &str, v: &Value) {
        let mut hotkey_changed = false;
        let mut gamepad_changed = false;
        {
            let mut s = match self.settings.write() {
                Ok(g) => g,
                Err(_) => return,
            };
            match k {
                "screenshot_folder" => {
                    if let Some(x) = v.as_str() {
                        s.screenshot_folder = x.to_string();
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
                        gamepad_changed = true;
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
                    if let Some(x) = v.as_str() {
                        if !x.is_empty() {
                            s.burst_folder = x.to_string();
                        }
                    }
                }
                "replay_seconds" => {
                    if let Some(x) = v.as_f64() {
                        let c = (x as f32).clamp(3.0, 15.0);
                        s.replay_seconds = ((c / 3.0).round() * 3.0).clamp(3.0, 15.0);
                    }
                }
                "replay_fps" => {
                    if let Some(x) = v.as_u64() {
                        s.replay_fps = match x {
                            0..=27 => 24,
                            28..=45 => 30,
                            _ => 60,
                        };
                    }
                }
                "replay_folder" => {
                    if let Some(x) = v.as_str() {
                        if !x.is_empty() {
                            s.replay_folder = x.to_string();
                        }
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
        if hotkey_changed {
            let vk = self
                .settings
                .read()
                .map(|s| s.hotkey_vk)
                .unwrap_or(0x2C);
            self.hotkey.update(vk, true);
        }
        if gamepad_changed {
            let mask = self
                .settings
                .read()
                .map(|s| s.gamepad_button)
                .unwrap_or(0x0020);
            let (m, b) = gamepad_bits(mask);
            self.gamepad.set_button(m, b);
        }
        self.dirty = true;
    }

    fn open_folder(&self, path: Option<&str>) {
        let folder = match path {
            Some(p) if !p.is_empty() => p.to_string(),
            _ => self
                .settings
                .read()
                .map(|s| s.screenshot_folder.clone())
                .unwrap_or_default(),
        };
        if folder.is_empty() {
            return;
        }
        let _ = std::process::Command::new("explorer").arg(folder).spawn();
    }

    fn handle_ipc(&mut self, raw: &str) {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        let t = v.get("t").and_then(|x| x.as_str()).unwrap_or("");
        match t {
            "ready" => {
                // 页面脚本就绪：先渲染首帧、再显示窗口，避免开窗瞬间白屏/阻滞
                self.dirty = true;
                if !self.shown {
                    self.push_state();
                    self.dirty = false;
                    let _ = self.main_window.set_visible(true);
                    let _ = self.main_window.set_focus();
                    self.shown = true;
                    log::info(&format!("启动: 窗口显示 {}ms", self.start.elapsed().as_millis()));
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
            "quit" => self.quit(),
            "winmin" => {
                let _ = self.main_window.set_minimized(true);
            }
            "winclose" => self.on_main_close(),
            "win_h" => {
                if let Some(h) = v.get("h").and_then(|x| x.as_f64()) {
                    let h = h.clamp(220.0, 1000.0);
                    self.main_window
                        .set_inner_size(LogicalSize::new(MAIN_W, h));
                }
            }
            "drag" => {
                if !self.pinned {
                    let _ = self.main_window.drag_window();
                }
            }
            _ => {}
        }
    }

    fn pump(&mut self) {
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
        while self.gamepad_rx.try_recv().is_ok() {
            gp += 1;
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
                    self.status = match kind {
                        "截图" => {
                            self.last_shot = detail.clone();
                            self.progress = None;
                            format!("已保存 · {short}")
                        }
                        "连拍" => format!("连拍完成 · {detail}"),
                        "回放缓存" | "回放录制" => format!("{detail}"),
                        "即时回放" => {
                            self.last_shot = detail.clone();
                            self.progress = None;
                            format!("回放已保存 · {short}")
                        }
                        _ => format!("{kind} · {short}"),
                    };
                    log::info(&format!("{kind}: {detail}"));
                }
                CaptureEvent::Progress { current, total } => {
                    self.progress = Some((current, total));
                    self.status = format!("连拍 {current}/{total}");
                }
                CaptureEvent::Error(e) => {
                    self.status = format!("错误：{e}");
                    log::error(&e);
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
                    let _ = self.main_window.set_visible(true);
                    let _ = self.main_window.set_focus();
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
        let gamepads: Vec<Value> = GAMEPAD_OPTIONS
            .iter()
            .map(|(n, m, _)| json!({ "name": n, "mask": m }))
            .collect();
        json!({
            "running": self.is_active(),
            "replayActive": self.replay_active,
            "mode": self.mode.as_u8(),
            "status": self.status,
            "lastShot": Self::basename(&self.last_shot),
            "progress": progress,
            "pinned": self.pinned,
            "hotkeys": hotkeys,
            "gamepads": gamepads,
            "settings": {
                "screenshot_folder": s.screenshot_folder,
                "hotkey_vk": s.hotkey_vk,
                "gamepad_button": s.gamepad_button,
                "burst_duration": s.burst_duration as f64,
                "burst_fps": s.burst_fps,
                "burst_folder": s.burst_folder,
                "replay_seconds": s.replay_seconds as f64,
                "replay_fps": s.replay_fps,
                "replay_folder": s.replay_folder,
                "minimize_to_tray": s.minimize_to_tray,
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
        .replace("__ICON_B64__", include_str!("../assets/icon_b64.txt").trim())
        .replace("/*__CSS__*/", include_str!("ui/main.css"))
        .replace("/*__JS__*/", include_str!("ui/main.js"))
}

pub fn run() -> Result<(), String> {
    let boot = Instant::now();
    let event_loop = EventLoop::new();

    let settings = Arc::new(RwLock::new(Settings::load()));
    let snap = settings.read().map(|s| s.clone()).unwrap_or_default();

    let (hotkey_tx, hotkey_rx) = mpsc::channel();
    let (gamepad_tx, gamepad_rx) = mpsc::channel();
    let (tray_tx, tray_rx) = mpsc::channel();

    let hotkey = HotkeyManager::new(hotkey_tx);
    hotkey.start(snap.hotkey_vk, true);
    let debounce = hotkey.debounce();
    let (gp_mask, gp_bit) = gamepad_bits(snap.gamepad_button);
    let mut gamepad = GamepadManager::new(gamepad_tx, snap.gamepad_enabled, debounce, gp_mask, gp_bit);
    gamepad.start();

    let (capture_tx, capture_rx, capture_handle) = capture::spawn(settings.clone());

    let tray = match TrayManager::new() {
        Ok(t) => Some(t),
        Err(e) => {
            log::warn(&format!("托盘初始化失败: {e}"));
            None
        }
    };

    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800) as f64;

    // 应用图标（运行期窗口图标；文件图标由 build.rs 编进 exe）
    let app_icon = image::load_from_memory(include_bytes!("../assets/app.png"))
        .ok()
        .and_then(|im| {
            let im = im.to_rgba8();
            let (w, h) = im.dimensions();
            Icon::from_rgba(im.into_raw(), w, h).ok()
        });

    let main_window = WindowBuilder::new()
        .with_title("ZZZ 截图")
        .with_inner_size(LogicalSize::new(MAIN_W, MAIN_H))
        .with_resizable(false)
        .with_decorations(false)
        .with_transparent(true)
        .with_visible(false)
        .with_window_icon(app_icon)
        .with_undecorated_shadow(true)
        .with_position(PhysicalPosition::new(screen_w - MAIN_W - 40.0, 70.0))
        .build(&event_loop)
        .map_err(|e| format!("创建主窗口失败: {e}"))?;
    log::info(&format!("启动: 主窗口创建 {}ms", boot.elapsed().as_millis()));

    let (ipc_tx, ipc_rx) = mpsc::channel::<IpcMsg>();
    let tx_main = ipc_tx.clone();

    let main_webview = WebViewBuilder::new()
        .with_html(main_html())
        .with_transparent(true)
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            let _ = tx_main.send(IpcMsg { raw: req.body().clone() });
        })
        .build(&main_window)
        .map_err(|e| format!("创建主 WebView 失败: {e}"))?;
    log::info(&format!("启动: WebView 创建 {}ms", boot.elapsed().as_millis()));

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
        mode: Mode::Normal,
        replay_active: false,
        pinned: false,
        status: "就绪".into(),
        last_shot: String::new(),
        progress: None,
        dirty: true,
        shown: false,
        start: boot,
        quitting: false,
        shutdown_done: false,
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
                    a.on_main_close();
                }
            }
            Event::LoopDestroyed => {
                a.shutdown();
                return;
            }
            _ => {}
        }

        a.pump();
        if a.dirty {
            a.push_state();
            a.dirty = false;
        }

        // 若脚本迟迟未 ready，5s 兜底显示（正常 <1.5s）
        if !a.shown && a.start.elapsed() > std::time::Duration::from_millis(5000) {
            let _ = a.main_window.set_visible(true);
            let _ = a.main_window.set_focus();
            a.shown = true;
            log::info(&format!("启动: 窗口显示(兜底) {}ms", a.start.elapsed().as_millis()));
        }

        if a.quitting {
            *control_flow = ControlFlow::Exit;
        } else {
            *control_flow = ControlFlow::WaitUntil(Instant::now() + a.poll_interval());
        }
    });
}
