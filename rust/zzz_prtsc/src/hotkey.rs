//! 三通道热键 + 看门狗：低级钩子 / RegisterHotKey / GetAsyncKeyState 轮询。
//! 所有通道只向 mpsc 投递事件，绝不跨线程调用 UI，绝不在此处截图。
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, PeekMessageW,
    PostMessageW, PostThreadMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, MSG, PM_REMOVE, WH_KEYBOARD_LL,
    WM_APP, WM_CLOSE, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WNDCLASSW,
};

const WM_HOOK: u32 = WM_APP + 1;
const HOTKEY_ID: i32 = 1;
/// PrintScreen 的虚拟键码：只有它才允许被钩子吞掉 / 独占注册。
const VK_SNAPSHOT: u32 = 0x2C;
const DEBOUNCE_MS: u64 = 120;
const MOD_NOREPEAT: u32 = 0x4000;

#[derive(Debug, Clone, Copy)]
pub enum HotkeyEvent {
    Screenshot { source: &'static str },
}

fn ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 跨通道统一防抖（原子 CAS，避免钩子与轮询重复触发）
#[derive(Default)]
pub struct Debounce {
    last: AtomicU64,
}

impl Debounce {
    pub fn try_fire(&self) -> bool {
        let now = ms_now();
        let mut cur = self.last.load(Ordering::Relaxed);
        loop {
            if now.saturating_sub(cur) < DEBOUNCE_MS {
                return false;
            }
            match self
                .last
                .compare_exchange_weak(cur, now, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(v) => cur = v,
            }
        }
    }
}

static HOOK_TID: AtomicU32 = AtomicU32::new(0);
static HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
static HOOK_VK: AtomicU32 = AtomicU32::new(0x2C);
static HOOK_ENABLED: AtomicBool = AtomicBool::new(true);
static HOOK_LAST_FIRE: AtomicU64 = AtomicU64::new(0);
static POLL_LAST_PRESS: AtomicU64 = AtomicU64::new(0);
static POLL_HELD: AtomicBool = AtomicBool::new(false);
static HOTKEY_WINDOW: AtomicIsize = AtomicIsize::new(0);
static HOTKEY_STATE: OnceLock<Mutex<(Sender<HotkeyEvent>, Arc<Debounce>)>> = OnceLock::new();

// SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
unsafe extern "system" fn hook_proc(ncode: i32, wparam: WPARAM, lparam: LPARAM) -> isize {
    if ncode >= 0 {
        let down = wparam == WM_KEYDOWN as usize || wparam == WM_SYSKEYDOWN as usize;
        let up = wparam == WM_KEYUP as usize || wparam == WM_SYSKEYUP as usize;
        if down || up {
            let k = &*(lparam as *const KBDLLHOOKSTRUCT);
            let cur = HOOK_VK.load(Ordering::Relaxed);
            // 只把当前热键转发给钩子线程：其它按键一个消息都不发，避免高频键位刷屏
            if k.vkCode == cur {
                let tid = HOOK_TID.load(Ordering::Relaxed);
                if tid != 0 {
                    PostThreadMessageW(tid, WM_HOOK, k.vkCode as WPARAM, if down { 1 } else { 0 });
                }
                // 只吞 PrintScreen（避免系统截图抢剪贴板）；换成 F9 等键时绝不吞，游戏照常收到
                if k.vkCode == VK_SNAPSHOT && HOOK_ENABLED.load(Ordering::Relaxed) {
                    return 1;
                }
            }
        }
    }
    CallNextHookEx(
        HOOK_HANDLE.load(Ordering::Relaxed) as HHOOK,
        ncode,
        wparam,
        lparam,
    )
}

// SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
unsafe extern "system" fn hotkey_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> isize {
    if msg == WM_HOTKEY {
        if let Some(state) = HOTKEY_STATE.get() {
            if let Ok(guard) = state.lock() {
                if guard.1.try_fire() {
                    let _ = guard.0.send(HotkeyEvent::Screenshot { source: "register" });
                    HOOK_LAST_FIRE.store(ms_now(), Ordering::Relaxed);
                }
            }
        }
        return 0;
    }
    if msg == WM_CLOSE {
        let _ = PostMessageW(hwnd, WM_QUIT, 0, 0);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn hook_loop(
    vk: u32,
    enabled: bool,
    tx: Sender<HotkeyEvent>,
    debounce: Arc<Debounce>,
    cancel: Arc<AtomicBool>,
) {
    // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
    HOOK_TID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    let hhook =
        // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), std::ptr::null_mut(), 0) };
    if hhook.is_null() {
        crate::log::error("安装 WH_KEYBOARD_LL 钩子失败");
        HOOK_TID.store(0, Ordering::SeqCst);
        return;
    }
    HOOK_HANDLE.store(hhook as isize, Ordering::SeqCst);
    HOOK_VK.store(vk, Ordering::Relaxed);
    HOOK_ENABLED.store(enabled, Ordering::Relaxed);
    crate::log::info("键盘钩子已安装");

    // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        if msg.message == WM_HOOK {
            // 每轮都读原子量：改热键/开关后立刻生效，不必等线程重启
            let key = msg.wParam as u32;
            let down = msg.lParam == 1;
            let cur = HOOK_VK.load(Ordering::Relaxed);
            let on = HOOK_ENABLED.load(Ordering::Relaxed);
            if down {
                if on && key == cur && debounce.try_fire() {
                    let _ = tx.send(HotkeyEvent::Screenshot { source: "hook" });
                    HOOK_LAST_FIRE.store(ms_now(), Ordering::Relaxed);
                }
            } else if key == cur {
                POLL_HELD.store(false, Ordering::Relaxed);
            }
        }
    }
    // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
    unsafe { UnhookWindowsHookEx(hhook) };
    HOOK_HANDLE.store(0, Ordering::SeqCst);
    HOOK_TID.store(0, Ordering::SeqCst);
    crate::log::info("键盘钩子已卸载");
}

fn register_loop(vk: u32, cancel: Arc<AtomicBool>) {
    // 只有 PrintScreen 才走独占注册：换成 F9 等键时独占会把键从游戏里抢走
    if vk != VK_SNAPSHOT {
        crate::log::info(&format!(
            "热键 0x{vk:X} 非 PrintScreen，跳过 RegisterHotKey（钩子+轮询已够）"
        ));
        return;
    }
    // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
    unsafe {
        let class_name: Vec<u16> = "ZZZ_PrtSc_Hotkey\0".encode_utf16().collect();
        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(hotkey_wndproc);
        wc.hInstance = std::ptr::null_mut();
        wc.lpszClassName = class_name.as_ptr();
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        HOTKEY_WINDOW.store(hwnd as isize, Ordering::SeqCst);
        if RegisterHotKey(hwnd, HOTKEY_ID, MOD_NOREPEAT, vk) == 0 {
            crate::log::warn(&format!("RegisterHotKey(0x{vk:X}) 失败，轮询通道仍可用"));
        } else {
            crate::log::info(&format!("RegisterHotKey(0x{vk:X}) 成功"));
        }

        // 用 PeekMessage + 短睡眠轮询：GetMessage 会永久阻塞，导致取消/改键时 join 卡死
        let mut msg: MSG = std::mem::zeroed();
        while !cancel.load(Ordering::Relaxed) {
            let mut got = false;
            while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
                got = true;
            }
            if !got {
                thread::sleep(Duration::from_millis(20));
            }
        }
        UnregisterHotKey(hwnd, HOTKEY_ID);
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
        HOTKEY_WINDOW.store(0, Ordering::SeqCst);
    }
}

fn poll_loop(_vk: u32, cancel: Arc<AtomicBool>, tx: Sender<HotkeyEvent>, debounce: Arc<Debounce>) {
    while !cancel.load(Ordering::Relaxed) {
        if !HOOK_ENABLED.load(Ordering::Relaxed) {
            POLL_HELD.store(false, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let vk = HOOK_VK.load(Ordering::Relaxed);
        // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
        let down = unsafe { GetAsyncKeyState(vk as i32) } < 0;
        if down {
            POLL_LAST_PRESS.store(ms_now(), Ordering::Relaxed);
            if !POLL_HELD.swap(true, Ordering::AcqRel) && debounce.try_fire() {
                let _ = tx.send(HotkeyEvent::Screenshot { source: "poll" });
            }
        } else {
            POLL_HELD.store(false, Ordering::Relaxed);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

struct HookSlot {
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

struct Inner {
    tx: Sender<HotkeyEvent>,
    debounce: Arc<Debounce>,
    cancel: Arc<AtomicBool>,
    hook: Mutex<Option<HookSlot>>,
    register: Mutex<Option<JoinHandle<()>>>,
    poll: Mutex<Option<JoinHandle<()>>>,
    watchdog: Mutex<Option<JoinHandle<()>>>,
    vk: Arc<AtomicU32>,
    enabled: Arc<AtomicBool>,
    misses: Arc<AtomicU32>,
    last_restart: Mutex<Instant>,
    /// 串行化重装：看门狗与手动改键可能并发重装钩子，避免留下重复的钩子线程
    restart_lock: Mutex<()>,
}

impl Inner {
    fn spawn_hook(self: &Arc<Self>, vk: u32, enabled: bool) {
        let cancel = Arc::new(AtomicBool::new(false));
        let tx = self.tx.clone();
        let db = self.debounce.clone();
        let c = cancel.clone();
        let handle = thread::spawn(move || hook_loop(vk, enabled, tx, db, c));
        *self.hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(HookSlot { handle, cancel });
        *self.last_restart.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn spawn_register(self: &Arc<Self>, vk: u32) {
        let cancel = self.cancel.clone();
        let handle = thread::spawn(move || register_loop(vk, cancel));
        *self.register.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    fn spawn_poll(self: &Arc<Self>, vk: u32) {
        let cancel = self.cancel.clone();
        let tx = self.tx.clone();
        let db = self.debounce.clone();
        let handle = thread::spawn(move || poll_loop(vk, cancel, tx, db));
        *self.poll.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    fn restart_hook(self: &Arc<Self>) {
        let _guard = self.restart_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let last = *self.last_restart.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() < Duration::from_secs(5) {
                return;
            }
        }
        crate::log::warn("检测到钩子失效，自动重装 WH_KEYBOARD_LL");
        let old = self.hook.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(slot) = old {
            slot.cancel.store(true, Ordering::Relaxed);
            let tid = HOOK_TID.load(Ordering::SeqCst);
            if tid != 0 {
                // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
                unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
            }
            let _ = slot.handle.join();
        }
        self.spawn_hook(
            self.vk.load(Ordering::Relaxed),
            self.enabled.load(Ordering::Relaxed),
        );
    }
}

pub struct HotkeyManager {
    inner: Arc<Inner>,
}

impl HotkeyManager {
    pub fn new(tx: Sender<HotkeyEvent>) -> Self {
        Self {
            inner: Arc::new(Inner {
                tx,
                debounce: Arc::new(Debounce::default()),
                cancel: Arc::new(AtomicBool::new(false)),
                hook: Mutex::new(None),
                register: Mutex::new(None),
                poll: Mutex::new(None),
                watchdog: Mutex::new(None),
                vk: Arc::new(AtomicU32::new(0x2C)),
                enabled: Arc::new(AtomicBool::new(true)),
                misses: Arc::new(AtomicU32::new(0)),
                last_restart: Mutex::new(Instant::now()),
                restart_lock: Mutex::new(()),
            }),
        }
    }

    pub fn debounce(&self) -> Arc<Debounce> {
        self.inner.debounce.clone()
    }

    pub fn start(&self, vk: u32, enabled: bool) {
        let inner = &self.inner;
        inner.vk.store(vk, Ordering::Relaxed);
        inner.enabled.store(enabled, Ordering::Relaxed);
        HOTKEY_STATE.get_or_init(|| Mutex::new((inner.tx.clone(), inner.debounce.clone())));
        inner.spawn_hook(vk, enabled);
        inner.spawn_register(vk);
        inner.spawn_poll(vk);

        let weak = Arc::downgrade(inner);
        let wd = thread::spawn(move || {
            while let Some(inner) = weak.upgrade() {
                if inner.cancel.load(Ordering::Relaxed) {
                    break;
                }
                thread::sleep(Duration::from_secs(2));
                let dead = inner
                    .hook
                    .lock()
                    .map(|g| g.as_ref().map(|s| s.handle.is_finished()).unwrap_or(true))
                    .unwrap_or(true);
                let press = POLL_LAST_PRESS.load(Ordering::Relaxed);
                let fire = HOOK_LAST_FIRE.load(Ordering::Relaxed);
                let now = ms_now();
                let missed =
                    press > 0 && press + 350 < now && press > fire + 350 && now - press < 60_000;
                if missed {
                    inner.misses.fetch_add(1, Ordering::Relaxed);
                }
                if dead || inner.misses.load(Ordering::Relaxed) >= 2 {
                    inner.misses.store(0, Ordering::Relaxed);
                    inner.restart_hook();
                }
            }
        });
        *inner.watchdog.lock().unwrap_or_else(|e| e.into_inner()) = Some(wd);
        crate::log::info(&format!("热键管理器启动 (VK=0x{vk:X}, enabled={enabled})"));
    }

    /// 运行时更新热键（会重启钩子与 RegisterHotKey 通道）
    pub fn update(&self, vk: u32, enabled: bool) {
        let inner = &self.inner;
        if inner.vk.load(Ordering::Relaxed) == vk
            && inner.enabled.load(Ordering::Relaxed) == enabled
        {
            return;
        }
        inner.vk.store(vk, Ordering::Relaxed);
        inner.enabled.store(enabled, Ordering::Relaxed);
        HOOK_VK.store(vk, Ordering::Relaxed);
        HOOK_ENABLED.store(enabled, Ordering::Relaxed);
        // 用户手动改热键必须立刻生效：绕开看门狗的 5 秒重装冷却
        *inner.last_restart.lock().unwrap_or_else(|e| e.into_inner()) =
            Instant::now() - Duration::from_secs(60);
        let old = inner
            .register
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = old {
            let hwnd = HOTKEY_WINDOW.load(Ordering::SeqCst) as HWND;
            if hwnd as isize != 0 {
                // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                let _ = h.join();
            }
            // hwnd==0（注册窗口没建起来）时不 join：该线程靠 cancel 轮询自行退出，
            // 直接 join 会把 UI 主线程卡死
        }
        inner.restart_hook();
        inner.spawn_register(vk);
    }

    pub fn stop(&self) {
        let inner = &self.inner;
        inner.cancel.store(true, Ordering::Relaxed);
        let tid = HOOK_TID.load(Ordering::SeqCst);
        if tid != 0 {
            // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        let hwnd = HOTKEY_WINDOW.load(Ordering::SeqCst) as HWND;
        if hwnd as isize != 0 {
            // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
        if let Some(h) = inner.poll.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
        if let Some(h) = inner
            .register
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        if let Some(h) = inner
            .watchdog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        if let Some(s) = inner.hook.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = s.handle.join();
        }
        crate::log::info("热键管理器已停止");
    }

    /// 带超时的停止：退出流程里用这个，绝不因为某个钩子线程卡住而让界面「未响应」。
    /// 超时后放弃 join（进程随后会直接结束，线程随之销毁）。
    pub fn shutdown(&self, timeout: Duration) {
        let inner = &self.inner;
        inner.cancel.store(true, Ordering::Relaxed);
        let tid = HOOK_TID.load(Ordering::SeqCst);
        if tid != 0 {
            // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
            unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) };
        }
        let hwnd = HOTKEY_WINDOW.load(Ordering::SeqCst) as HWND;
        if hwnd as isize != 0 {
            // SAFETY: Win32 钩子/消息 FFI：句柄由安装时返回并在本模块内管理，参数为有效窗口/线程 id
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }

        let deadline = Instant::now() + timeout;
        let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
        if let Some(h) = inner.poll.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handles.push(h);
        }
        if let Some(h) = inner
            .register
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handles.push(h);
        }
        if let Some(h) = inner
            .watchdog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handles.push(h);
        }
        if let Some(s) = inner.hook.lock().unwrap_or_else(|e| e.into_inner()).take() {
            handles.push(s.handle);
        }

        for h in handles {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                crate::log::warn("热键线程未在超时内结束，放弃等待");
                break;
            }
            // 逐个 join，但不阻塞超过总超时（std 没有带超时的 join，用轮询 is_finished 兜底）
            let spin_deadline = Instant::now() + remain;
            while !h.is_finished() && Instant::now() < spin_deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
        crate::log::info("热键管理器已停止（带超时）");
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        if !self.inner.cancel.load(Ordering::Relaxed) {
            self.stop();
        }
    }
}
