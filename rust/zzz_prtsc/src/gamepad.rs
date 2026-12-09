//! 手柄输入：**完全对齐 Python 1.1.3 版的行为**。
//!
//! 旧版的识别逻辑（已实测确认）：
//!   1) 先试 XInput —— View/Back 键（掩码 0x0020），按钮索引 5
//!   2) 再试 winmm 的 joyGetDevCapsA —— 按**设备名**判断类型，但**任何手柄都用按钮索引 8**
//!   3) 关键：PS5 在 Windows 上常被注册成通用名
//!      （实测本机叫「Microsoft 电脑游戏控制器」，15 个按钮），
//!      名字不带 Sony/DualSense，旧版照样按 generic 处理并监听 index 8。
//!      所以「名字匹配」只决定显示文案，**不影响能否触发**。
//!
//! 本实现照搬这套：winmm 优先（本机 PS5 走这条），XInput 兜底。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use libloading::{Library, Symbol};

use crate::hotkey::Debounce;

#[derive(Debug, Clone)]
pub enum GamepadEvent {
    /// 触发截图
    Screenshot,
    /// 识别到手柄（显示用）
    Connected(String),
    /// 手柄断开
    Disconnected,
    /// 手动检测完成
    RescanDone,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XInputGamepad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    thumb_lx: i16,
    thumb_ly: i16,
    thumb_rx: i16,
    thumb_ry: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XInputState {
    packet: u32,
    gamepad: XInputGamepad,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct JoyInfoEx {
    size: u32,
    flags: u32,
    x: u32,
    y: u32,
    z: u32,
    r: u32,
    u: u32,
    v: u32,
    buttons: u32,
    button_number: u32,
    pov: u32,
    reserved1: u32,
    reserved2: u32,
}

#[repr(C)]
struct JoyCaps {
    mid: u16,
    pid: u16,
    pname: [u8; 32],
    xmin: u32,
    xmax: u32,
    ymin: u32,
    ymax: u32,
    zmin: u32,
    zmax: u32,
    num_buttons: u32,
    period_min: u32,
    period_max: u32,
    rmin: u32,
    rmax: u32,
    umin: u32,
    umax: u32,
    vmin: u32,
    vmax: u32,
    caps: u32,
    max_axes: u32,
    num_axes: u32,
    max_buttons: u32,
    reg_key: [u8; 32],
    oem_vxd: [u8; 260],
}

impl Default for JoyCaps {
    fn default() -> Self {
        // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
        unsafe { std::mem::zeroed() }
    }
}

impl JoyCaps {
    fn name(&self) -> String {
        let end = self
            .pname
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.pname.len());
        // 旧版用 GBK 解码；这里先按 UTF-8 试，失败用 GBK 表直接映射不可行，
        // 简单起见做 ASCII 过滤 + 原文展示
        let raw = &self.pname[..end];
        String::from_utf8_lossy(raw).trim().to_string()
    }
}

type XInputGetState = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
type JoyGetNumDevs = unsafe extern "system" fn() -> u32;
type JoyGetDevCapsA = unsafe extern "system" fn(u32, *mut JoyCaps, u32) -> u32;
type JoyGetPosEx = unsafe extern "system" fn(u32, *mut JoyInfoEx) -> u32;

struct XInputApi {
    _lib: Library,
    get_state: Symbol<'static, XInputGetState>,
}

struct WinmmApi {
    _lib: Library,
    num_devs: Symbol<'static, JoyGetNumDevs>,
    dev_caps: Symbol<'static, JoyGetDevCapsA>,
    get_pos: Symbol<'static, JoyGetPosEx>,
}

fn load_xinput() -> Option<XInputApi> {
    for name in ["xinput1_4.dll", "xinput1_3.dll", "xinput9_1_0.dll"] {
        // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
        unsafe {
            if let Ok(lib) = Library::new(name) {
                if let Ok(sym) = lib.get::<XInputGetState>(b"XInputGetState") {
                    let sym: Symbol<'static, XInputGetState> = std::mem::transmute(sym);
                    return Some(XInputApi {
                        _lib: lib,
                        get_state: sym,
                    });
                }
            }
        }
    }
    None
}

fn load_winmm() -> Option<WinmmApi> {
    // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
    unsafe {
        let lib = Library::new("winmm.dll").ok()?;
        let num = lib.get::<JoyGetNumDevs>(b"joyGetNumDevs").ok()?;
        let caps = lib.get::<JoyGetDevCapsA>(b"joyGetDevCapsA").ok()?;
        let pos = lib.get::<JoyGetPosEx>(b"joyGetPosEx").ok()?;
        let num: Symbol<'static, JoyGetNumDevs> = std::mem::transmute(num);
        let caps: Symbol<'static, JoyGetDevCapsA> = std::mem::transmute(caps);
        let pos: Symbol<'static, JoyGetPosEx> = std::mem::transmute(pos);
        Some(WinmmApi {
            _lib: lib,
            num_devs: num,
            dev_caps: caps,
            get_pos: pos,
        })
    }
}

// ---------------- 管理器 ----------------

/// 检测结果
struct Detected {
    api: Api,
    dev_id: u32,
    name: String,
    num_buttons: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Api {
    XInput,
    Winmm,
}

pub struct GamepadManager {
    tx: Sender<GamepadEvent>,
    enabled: Arc<AtomicBool>,
    debounce: Arc<Debounce>,
    cancel: Arc<AtomicBool>,
    rescan: Arc<AtomicBool>,
    connected: Arc<Mutex<bool>>,
    handle: Option<JoinHandle<()>>,
}

impl GamepadManager {
    pub fn new(tx: Sender<GamepadEvent>, enabled: bool, debounce: Arc<Debounce>) -> Self {
        Self {
            tx,
            enabled: Arc::new(AtomicBool::new(enabled)),
            debounce,
            cancel: Arc::new(AtomicBool::new(false)),
            rescan: Arc::new(AtomicBool::new(false)),
            connected: Arc::new(Mutex::new(false)),
            handle: None,
        }
    }

    pub fn request_rescan(&self) {
        self.rescan.store(true, Ordering::Relaxed);
    }

    pub fn start(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let tx = self.tx.clone();
        let enabled = self.enabled.clone();
        let debounce = self.debounce.clone();
        let cancel = self.cancel.clone();
        let rescan = self.rescan.clone();
        let connected = self.connected.clone();

        self.handle = Some(thread::spawn(move || {
            let xinput = load_xinput();
            let winmm = load_winmm();

            let mut det: Option<Detected> = None;
            let mut prev_xinput: u16 = 0;
            let mut prev_joy_buttons: u32 = 0;
            let mut idle_streak: u32 = 0;
            let mut last_probe = std::time::Instant::now();

            while !cancel.load(Ordering::Relaxed) {
                if !enabled.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(400));
                    continue;
                }

                // 手动检测标志：swap 会清掉，先记下来，后面用它决定是否回 RescanDone
                let manual = rescan.swap(false, Ordering::Relaxed);
                // 周期复查：已连接手柄被拔掉时 det 会一直是 Some，原逻辑永远发现不了断连
                if det.is_some() && last_probe.elapsed() >= Duration::from_secs(2) {
                    last_probe = std::time::Instant::now();
                    if detect(&xinput, &winmm).is_none() {
                        det = None;
                        if let Ok(mut c) = connected.lock() {
                            *c = false;
                        }
                        let _ = tx.send(GamepadEvent::Disconnected);
                        crate::log::info("手柄已断开（周期检测）");
                    }
                }
                let want_scan = manual || det.is_none();

                if want_scan {
                    if det.is_some() {
                        if let Ok(mut c) = connected.lock() {
                            *c = false;
                        }
                        let _ = tx.send(GamepadEvent::Disconnected);
                    }
                    det = detect(&xinput, &winmm);
                    match &det {
                        Some(d) => {
                            crate::log::info(&format!(
                                "手柄已连接: {} (API={}, 按钮数={})",
                                d.name,
                                if d.api == Api::XInput {
                                    "xinput"
                                } else {
                                    "winmm"
                                },
                                d.num_buttons
                            ));
                            let _ = tx.send(GamepadEvent::Connected(d.name.clone()));
                            if let Ok(mut c) = connected.lock() {
                                *c = true;
                            }
                            prev_xinput = 0;
                            prev_joy_buttons = 0;
                        }
                        None => {
                            crate::log::info("未检测到手柄");
                        }
                    }
                    // 手动检测才回 RescanDone（用 manual 而不是再读 rescan，后者已被清掉）
                    if manual {
                        let _ = tx.send(GamepadEvent::RescanDone);
                    }
                }

                if let Some(d) = &det {
                    let mut changed = false;
                    match d.api {
                        Api::XInput => {
                            if let Some(api) = &xinput {
                                let mut st = XInputState::default();
                                // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
                                if unsafe { (api.get_state)(d.dev_id, &mut st) } == 0 {
                                    // 旧版：XInput 的 Share = VIEW/BACK（0x0020），按钮索引 5
                                    const XINPUT_BACK: u16 = 0x0020;
                                    let now = st.gamepad.buttons & XINPUT_BACK;
                                    let old = prev_xinput & XINPUT_BACK;
                                    if now != 0 && old == 0 {
                                        fire(&tx, &debounce, "手柄(View)");
                                        changed = true;
                                    }
                                    prev_xinput = st.gamepad.buttons;
                                }
                            }
                        }
                        Api::Winmm => {
                            if let Some(api) = &winmm {
                                // SAFETY: size 取自实际结构布局，其余字段走 Default
                                let mut info = JoyInfoEx {
                                    size: std::mem::size_of::<JoyInfoEx>() as u32,
                                    flags: 0x0000_0080, // JOY_RETURNBUTTONS
                                    ..Default::default()
                                };
                                // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
                                if unsafe { (api.get_pos)(d.dev_id, &mut info) } == 0 {
                                    // 旧版：任何 winmm 手柄都监听 **按钮索引 8**（bit 8）
                                    const SHARE_IDX: u32 = 8;
                                    let mask = 1u32 << SHARE_IDX;
                                    let now = info.buttons & mask;
                                    let old = prev_joy_buttons & mask;
                                    if now != 0 && old == 0 {
                                        fire(&tx, &debounce, "手柄(Share)");
                                        changed = true;
                                    }
                                    prev_joy_buttons = info.buttons;
                                }
                            }
                        }
                    }
                    if changed {
                        idle_streak = 0;
                    } else {
                        idle_streak += 1;
                    }
                    let wait = if idle_streak < 20 {
                        50
                    } else if idle_streak < 200 {
                        100
                    } else {
                        200
                    };
                    thread::sleep(Duration::from_millis(wait));
                } else {
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }));
        crate::log::info("手柄监控已启动（winmm + XInput，对齐 1.1.3 版行为）");
    }

    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        crate::log::info("手柄监控已停止");
    }
}

impl Drop for GamepadManager {
    fn drop(&mut self) {
        if self.handle.is_some() {
            self.stop();
        }
    }
}

fn fire(tx: &Sender<GamepadEvent>, debounce: &Debounce, source: &str) {
    if debounce.try_fire() {
        crate::log::info(&format!("{source} 触发截图"));
        let _ = tx.send(GamepadEvent::Screenshot);
    }
}

/// 检测手柄：XInput 优先，其次 winmm（与 1.1.3 版一致）
fn detect(xinput: &Option<XInputApi>, winmm: &Option<WinmmApi>) -> Option<Detected> {
    // 1) XInput
    if let Some(api) = xinput {
        for uid in 0..4u32 {
            let mut st = XInputState::default();
            // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
            if unsafe { (api.get_state)(uid, &mut st) } == 0 {
                return Some(Detected {
                    api: Api::XInput,
                    dev_id: uid,
                    name: format!("Xbox 控制器 {}", uid + 1),
                    num_buttons: 16,
                });
            }
        }
    }
    // 2) winmm —— 任何设备都接受（旧版行为），名字只用于显示
    if let Some(api) = winmm {
        // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
        let n = unsafe { (api.num_devs)() }.min(16);
        for dev_id in 0..n {
            let mut caps = JoyCaps::default();
            let r =
                // SAFETY: XInput/winmm FFI：设备句柄与输出结构体由调用方提供，长度/布局正确
                unsafe { (api.dev_caps)(dev_id, &mut caps, std::mem::size_of::<JoyCaps>() as u32) };
            if r == 0 {
                let raw = caps.name();
                let label = classify(&raw, caps.num_buttons);
                return Some(Detected {
                    api: Api::Winmm,
                    dev_id,
                    name: label,
                    num_buttons: caps.num_buttons,
                });
            }
        }
    }
    None
}

/// 名字只决定显示文案；**所有 winmm 手柄都按按钮索引 8 处理**（旧版行为）
fn classify(raw: &str, num_buttons: u32) -> String {
    let low = raw.to_lowercase();
    if low.contains("sony")
        || low.contains("dualsense")
        || low.contains("ps5")
        || low.contains("wireless controller")
    {
        "PS5 DualSense".to_string()
    } else if low.contains("switch") || low.contains("pro controller") {
        "Switch Pro".to_string()
    } else if raw.is_empty() {
        format!("手柄（{} 键）", num_buttons)
    } else {
        // 本机 PS5 走这里：名字是「Microsoft 电脑游戏控制器」
        format!("手柄 · {}（{} 键）", raw, num_buttons)
    }
}
