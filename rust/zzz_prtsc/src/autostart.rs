//! 开机自启动：写当前用户的 Run 注册表项。
//!
//! 位置：HKCU\Software\Microsoft\Windows\CurrentVersion\Run
//! 值名：ZZZ-PrtSc，值为 exe 完整路径（带引号，防空格路径被截断）。
//! 只动当前用户，不需要管理员权限，卸载时删掉这一项即可。

#[cfg(target_os = "windows")]
pub fn apply(enable: bool) -> bool {
    use std::ptr::null_mut;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            key: isize,
            sub: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            desired: u32,
            sec: *mut std::ffi::c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            key: isize,
            name: *const u16,
            reserved: u32,
            ty: u32,
            data: *const u8,
            len: u32,
        ) -> i32;
        fn RegDeleteValueW(key: isize, name: *const u16) -> i32;
        fn RegCloseKey(key: isize) -> i32;
    }

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let sub = wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let name = wide("ZZZ-PrtSc");
    let mut hkey: isize = 0;
    let mut disp: u32 = 0;
    // SAFETY: Win32 注册表 FFI：句柄与缓冲区在函数内构造并校验
    unsafe {
        let r = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            null_mut(),
            0,
            KEY_SET_VALUE,
            null_mut(),
            &mut hkey,
            &mut disp,
        );
        if r != 0 {
            crate::log::warn(&format!("自启动：打开注册表失败 (代码 {r})"));
            return false;
        }
        if enable {
            let exe = std::env::current_exe()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if exe.is_empty() {
                RegCloseKey(hkey);
                return false;
            }
            let cmd = format!("\"{exe}\"");
            let data = wide(&cmd);
            let bytes = data.as_ptr() as *const u8;
            let len = (data.len() * 2) as u32;
            let r = RegSetValueExW(hkey, name.as_ptr(), 0, REG_SZ, bytes, len);
            RegCloseKey(hkey);
            if r == 0 {
                crate::log::info(&format!("自启动已开启: {cmd}"));
                true
            } else {
                crate::log::warn(&format!("自启动写入失败 (代码 {r})"));
                false
            }
        } else {
            let r = RegDeleteValueW(hkey, name.as_ptr());
            RegCloseKey(hkey);
            if r == 0 || r == 2 {
                // 2 = 值不存在，也视为成功
                crate::log::info("自启动已关闭");
                true
            } else {
                crate::log::warn(&format!("自启动移除失败 (代码 {r})"));
                false
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn apply(_enable: bool) -> bool {
    false
}
