//! 系统托盘：纯 Win32(Shell_NotifyIcon) 实现，独立线程跑消息循环，
//! 事件经内部 mpsc 通道回传，主线程 UI 循环里用 poll() 轮询转发。
//! 自绘 32x32 渐变 "Z" 图标；右键弹出菜单，左键/双击恢复主窗口。
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu,
    TranslateMessage, HICON, ICONINFO, MF_SEPARATOR, MF_STRING, MSG, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

#[derive(Debug, Clone, Copy)]
pub enum TrayEvent {
    Show,
    Screenshot,
    BurstMode,
    ReplayMode,
    ToggleWidget,
    Quit,
}

static TX: Mutex<Option<Sender<TrayEvent>>> = Mutex::new(None);

pub struct TrayManager {
    rx: Receiver<TrayEvent>,
    hwnd: usize,
    thread: Option<JoinHandle<()>>,
}

fn wide(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

fn send_event(ev: TrayEvent) {
    if let Ok(g) = TX.lock() {
        if let Some(tx) = g.as_ref() {
            let _ = tx.send(ev);
        }
    }
}

fn cmd_event(id: u32) -> Option<TrayEvent> {
    match id {
        1 => Some(TrayEvent::Show),
        2 => Some(TrayEvent::Screenshot),
        3 => Some(TrayEvent::BurstMode),
        4 => Some(TrayEvent::ReplayMode),
        5 => Some(TrayEvent::ToggleWidget),
        6 => Some(TrayEvent::Quit),
        _ => None,
    }
}

// 自绘 32x32 圆角图标（绝区零荧光绿 #d8fa00 + 墨黑 Z，与主界面 logo 同色系）
fn make_hicon() -> HICON {
    // SAFETY: Shell_NotifyIcon 等 Win32 消息 API：结构体按 ABI 布局构造，句柄有效
    unsafe {
        let w = 32i32;
        let h = 32i32;
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // 顶部向下
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut c_void = null_mut();
        let hdc = GetDC(null_mut());
        let color = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ReleaseDC(null_mut(), hdc);
        if color.is_null() || bits.is_null() {
            return LoadIconW(null_mut(), 32512 as *const u16);
        }

        let px = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        // 绝区零荧光绿 → 略深一档，保证在深色任务栏上够亮
        let c1 = (216f32, 250f32, 0f32);
        let c2 = (176f32, 208f32, 0f32);
        let ink = (10f32, 11f32, 8f32);
        for y in 0..h {
            for x in 0..w {
                let fx = x as f32 + 0.5;
                let fy = y as f32 + 0.5;
                let r = 7.0f32;
                let cx = fx.clamp(r, w as f32 - r);
                let cy = fy.clamp(r, h as f32 - r);
                let d = ((fx - cx).powi(2) + (fy - cy).powi(2)).sqrt();
                let inside = d <= r;

                let mut glyph = false;
                if (9.0..=23.0).contains(&fx) && (9.0..=23.0).contains(&fy) {
                    if (9.0..=12.0).contains(&fy) || (20.0..=23.0).contains(&fy) {
                        glyph = true;
                    } else {
                        let xc = 23.0 - (fy - 9.0);
                        if (fx - xc).abs() <= 1.6 {
                            glyph = true;
                        }
                    }
                }

                let idx = ((y * w + x) * 4) as usize;
                if !inside {
                    px[idx] = 0;
                    px[idx + 1] = 0;
                    px[idx + 2] = 0;
                    px[idx + 3] = 0;
                    continue;
                }
                let t = ((fx / w as f32) + (fy / h as f32)) / 2.0;
                let (mut rr, mut gg, mut bb) = (
                    c1.0 + (c2.0 - c1.0) * t,
                    c1.1 + (c2.1 - c1.1) * t,
                    c1.2 + (c2.2 - c1.2) * t,
                );
                if glyph {
                    rr = ink.0;
                    gg = ink.1;
                    bb = ink.2;
                }
                px[idx] = bb as u8;
                px[idx + 1] = gg as u8;
                px[idx + 2] = rr as u8;
                px[idx + 3] = 255;
            }
        }

        let mask_bytes = (w as usize).div_ceil(16) * 2 * h as usize;
        let zero = vec![0u8; mask_bytes];
        let mask = CreateBitmap(w, h, 1, 1, zero.as_ptr() as *const c_void);
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color as HGDIOBJ);
        DeleteObject(mask as HGDIOBJ);
        if icon.is_null() {
            LoadIconW(null_mut(), 32512 as *const u16)
        } else {
            icon
        }
    }
}

// SAFETY: Shell_NotifyIcon 等 Win32 消息 API：结构体按 ABI 布局构造，句柄有效
unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(menu, MF_STRING, 1, wide("显示主窗口").as_ptr());
    AppendMenuW(menu, MF_STRING, 2, wide("截图").as_ptr());
    AppendMenuW(menu, MF_STRING, 3, wide("连拍模式").as_ptr());
    AppendMenuW(menu, MF_STRING, 4, wide("即时回放").as_ptr());
    AppendMenuW(menu, MF_STRING, 5, wide("钉住 / 取消钉住窗口").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, 6, wide("退出").as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    if cmd > 0 {
        if let Some(ev) = cmd_event(cmd as u32) {
            send_event(ev);
        }
    }
}

// SAFETY: Shell_NotifyIcon 等 Win32 消息 API：结构体按 ABI 布局构造，句柄有效
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as u32;
            if let Some(ev) = cmd_event(id) {
                send_event(ev);
            }
            0
        }
        m if m == WM_APP + 1 => {
            let mouse = (lp as u32) & 0xFFFF;
            match mouse {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send_event(TrayEvent::Show),
                WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                _ => {}
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn run_tray(tx: Sender<TrayEvent>, hwnd_tx: Sender<usize>, icon: usize) {
    // SAFETY: Shell_NotifyIcon 等 Win32 消息 API：结构体按 ABI 布局构造，句柄有效
    unsafe {
        let hinst = GetModuleHandleW(null());
        let cls = wide("ZzzTrayWnd");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: icon as HICON,
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: cls.as_ptr(),
        };
        RegisterClassW(&wc);

        if let Ok(mut g) = TX.lock() {
            *g = Some(tx);
        }

        let title = wide("zzz_tray");
        // 必须是真实的（隐藏）顶层窗口：消息专用窗口 HWND_MESSAGE 无法承载 TrackPopupMenu，
        // SetForegroundWindow 对它也无效，表现就是右键菜单弹出即消失、点不到任何菜单项。
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            if icon != 0 {
                DestroyIcon(icon as HICON);
            }
            let _ = hwnd_tx.send(0);
            return;
        }

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_APP + 1;
        nid.hIcon = icon as HICON;
        let tip = wide("ZZZ 截图工具");
        let n = tip.len().min(127);
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        Shell_NotifyIconW(NIM_ADD, &nid);

        let _ = hwnd_tx.send(hwnd as usize);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let mut del: NOTIFYICONDATAW = std::mem::zeroed();
        del.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        del.hWnd = hwnd;
        del.uID = 1;
        Shell_NotifyIconW(NIM_DELETE, &del);
        if icon != 0 {
            DestroyIcon(icon as HICON);
        }
        if let Ok(mut g) = TX.lock() {
            *g = None;
        }
    }
}

impl TrayManager {
    pub fn new() -> Result<Self, String> {
        let (tx, rx) = channel();
        let (hx_tx, hx_rx) = channel::<usize>();
        let icon = make_hicon() as usize;
        let thread = std::thread::Builder::new()
            .name("zzz-tray".into())
            .spawn(move || run_tray(tx, hx_tx, icon))
            .map_err(|e| e.to_string())?;
        let hwnd = hx_rx.recv_timeout(Duration::from_secs(3)).unwrap_or(0);
        Ok(Self {
            rx,
            hwnd,
            thread: Some(thread),
        })
    }

    pub fn poll(&self, tx: &Sender<TrayEvent>) {
        while let Ok(ev) = self.rx.try_recv() {
            let _ = tx.send(ev);
        }
    }
}

impl Drop for TrayManager {
    fn drop(&mut self) {
        // 只投递退出消息，不 join —— 消息循环线程自己会 post quit 并清理图标。
        // 退出流程里 join 一个可能卡在 GetMessage 上的线程是「未响应」的经典来源。
        if self.hwnd != 0 {
            // SAFETY: Shell_NotifyIcon 等 Win32 消息 API：结构体按 ABI 布局构造，句柄有效
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        self.thread.take();
    }
}
