//! 手柄输入：XInput(1_4 → 9_1_0) + winmm 传统手柄，动态加载，零静态依赖。
use crate::hotkey::Debounce;
use libloading::{Library, Symbol};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

// 手柄按键可配置：分别保存「XInput 按钮掩码」与「winmm 按钮位」，
// 由设置界面选择，默认 Back/View(0x0020)，兼容 PS5 Create(winmm bit8)。

#[derive(Debug, Clone, Copy)]
pub enum GamepadEvent {
    Screenshot,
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

type XInputGetState = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
type JoyGetNumDevs = unsafe extern "system" fn() -> u32;
type JoyGetPosEx = unsafe extern "system" fn(u32, *mut JoyInfoEx) -> u32;

struct XInputApi {
    _lib: Library,
    get_state: Symbol<'static, XInputGetState>,
}

struct WinmmApi {
    _lib: Library,
    num_devs: Symbol<'static, JoyGetNumDevs>,
    get_pos: Symbol<'static, JoyGetPosEx>,
}

fn load_xinput() -> Option<XInputApi> {
    for name in ["xinput1_4.dll", "xinput1_3.dll", "xinput9_1_0.dll"] {
        unsafe {
            if let Ok(lib) = Library::new(name) {
                if let Ok(sym) = lib.get::<XInputGetState>(b"XInputGetState") {
                    let sym: Symbol<'static, XInputGetState> = std::mem::transmute(sym);
                    return Some(XInputApi { _lib: lib, get_state: sym });
                }
            }
        }
    }
    None
}

fn load_winmm() -> Option<WinmmApi> {
    unsafe {
        let lib = Library::new("winmm.dll").ok()?;
        let num = lib.get::<JoyGetNumDevs>(b"joyGetNumDevs").ok()?;
        let pos = lib.get::<JoyGetPosEx>(b"joyGetPosEx").ok()?;
        let num: Symbol<'static, JoyGetNumDevs> = std::mem::transmute(num);
        let pos: Symbol<'static, JoyGetPosEx> = std::mem::transmute(pos);
        Some(WinmmApi { _lib: lib, num_devs: num, get_pos: pos })
    }
}

fn dispatch(tx: &Sender<GamepadEvent>, debounce: &Debounce) {
    if debounce.try_fire() {
        let _ = tx.send(GamepadEvent::Screenshot);
    }
}

fn edge_xinput(new: u16, old: &mut u16, mask: u16, tx: &Sender<GamepadEvent>, debounce: &Debounce) {
    if (new & !*old) & mask != 0 {
        dispatch(tx, debounce);
    }
    *old = new;
}

fn edge_winmm(new: u32, old: &mut u32, bit: u32, tx: &Sender<GamepadEvent>, debounce: &Debounce) {
    if (new & !*old) & bit != 0 {
        dispatch(tx, debounce);
    }
    *old = new;
}

pub struct GamepadManager {
    tx: Sender<GamepadEvent>,
    enabled: Arc<AtomicBool>,
    debounce: Arc<Debounce>,
    mask: Arc<AtomicU32>,
    bit: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl GamepadManager {
    pub fn new(
        tx: Sender<GamepadEvent>,
        enabled: bool,
        debounce: Arc<Debounce>,
        xinput_mask: u32,
        winmm_bit: u32,
    ) -> Self {
        Self {
            tx,
            enabled: Arc::new(AtomicBool::new(enabled)),
            debounce,
            mask: Arc::new(AtomicU32::new(xinput_mask)),
            bit: Arc::new(AtomicU32::new(winmm_bit)),
            cancel: Arc::new(AtomicBool::new(false)),
            handle: None,
        }
    }

    #[allow(dead_code)]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// 切换绑定的手柄按键（XInput 掩码 + winmm 按钮位）
    pub fn set_button(&self, xinput_mask: u32, winmm_bit: u32) {
        self.mask.store(xinput_mask, Ordering::Relaxed);
        self.bit.store(winmm_bit, Ordering::Relaxed);
    }

    pub fn start(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let tx = self.tx.clone();
        let enabled = self.enabled.clone();
        let debounce = self.debounce.clone();
        let mask = self.mask.clone();
        let bit = self.bit.clone();
        let cancel = self.cancel.clone();
        self.handle = Some(thread::spawn(move || {
            let xinput = load_xinput();
            let winmm = load_winmm();
            if xinput.is_none() && winmm.is_none() {
                crate::log::info("未检测到手柄 API，手柄通道休眠");
            }
            let mut prev_x = [0u16; 4];
            let mut prev_joy = 0u32;
            let mut idle_polls = 0u32;
            while !cancel.load(Ordering::Relaxed) {
                if !enabled.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(200));
                    continue;
                }
                let m = mask.load(Ordering::Relaxed) as u16;
                let b = bit.load(Ordering::Relaxed);
                let mut active = false;
                if let Some(api) = &xinput {
                    for i in 0..4u32 {
                        let mut state = XInputState::default();
                        let code = unsafe { (api.get_state)(i, &mut state) };
                        if code == 0 {
                            active = true;
                            edge_xinput(state.gamepad.buttons, &mut prev_x[i as usize], m, &tx, &debounce);
                        } else {
                            prev_x[i as usize] = 0;
                        }
                    }
                }
                if let Some(api) = &winmm {
                    let num = unsafe { (api.num_devs)() };
                    if num > 0 {
                        let mut info = JoyInfoEx::default();
                        info.size = std::mem::size_of::<JoyInfoEx>() as u32;
                        info.flags = 0x0000_0001; // JOY_RETURNBUTTONS
                        if unsafe { (api.get_pos)(0, &mut info) } == 0 {
                            active = true;
                            edge_winmm(info.buttons, &mut prev_joy, b, &tx, &debounce);
                        }
                    }
                }
                if active {
                    idle_polls = 0;
                    thread::sleep(Duration::from_millis(50));
                } else {
                    idle_polls += 1;
                    thread::sleep(Duration::from_millis(if idle_polls > 10 { 300 } else { 100 }));
                }
            }
        }));
        crate::log::info("手柄监控已启动");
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
