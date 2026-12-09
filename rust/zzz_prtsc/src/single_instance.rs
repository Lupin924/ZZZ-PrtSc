//! 单实例守卫：用命名互斥体（Named Mutex）保证同一时间只有一个进程。
//!
//! 第二个实例启动时会检测到互斥体已存在，立即把已有窗口拉到前台然后退出。
//! 互斥体随进程结束自动释放，无需清理逻辑。

use std::ffi::c_void;

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attrs: *mut c_void, initial_owner: i32, name: *const u16) -> isize;
    fn GetLastError() -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> isize;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn IsIconic(hwnd: isize) -> i32;
}

const ERROR_ALREADY_EXISTS: u32 = 183;
const SW_RESTORE: i32 = 9;
const SW_SHOW: i32 = 5;

/// 互斥体句柄，进程生命周期内不关闭（Drop 时不释放，由系统回收）
static mut MUTEX: isize = 0;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 尝试成为唯一实例。
/// 返回 true  = 我是第一个（继续启动）
/// 返回 false = 已有实例在跑（已把它的窗口拉到前台，调用方应直接退出）
pub fn acquire(app_title: &str) -> bool {
    let name = wide("Local\\ZZZ-PrtSc-SingleInstance");
    // SAFETY: CreateMutexW FFI：名称为本地静态字符串，返回句柄由本进程持有
    unsafe {
        let h = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
        let err = GetLastError();
        MUTEX = h;
        if h == 0 {
            // 拿不到互斥体（权限异常等）：宁可不拦，也别把自己挡在门外
            crate::log::warn("单实例互斥体创建失败，按首实例继续启动");
            return true;
        }
        if err == ERROR_ALREADY_EXISTS {
            // 已有实例：尝试把它的窗口激活
            let title = wide(app_title);
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if hwnd != 0 {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                } else {
                    ShowWindow(hwnd, SW_SHOW);
                }
                SetForegroundWindow(hwnd);
            }
            crate::log::info("检测到已有实例在运行，激活旧窗口后退出");
            return false;
        }
        true
    }
}
