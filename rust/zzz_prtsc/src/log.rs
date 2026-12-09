//! 极简文件日志：无第三方依赖、无后台线程，单条写入 <0.1ms。
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<std::sync::Mutex<Option<std::fs::File>>> = OnceLock::new();

/// 可写数据目录：MSIX 打包后 `current_dir()` 是只读的包安装目录，不能往里写；
/// 且 MSIX full-trust 进程里 `%LOCALAPPDATA%` 环境变量可能缺失或被裁剪。
/// 统一改为可写位置——优先用 Win32 SHGetKnownFolderPath(FOLDERID_LocalAppData) 拿真实
/// 的本地 AppData，再退回环境变量，最后退回 current_dir。
/// settings.json / 日志 / 默认截图目录都基于它，保证 MSIX 下配置与日志能正常落盘。
pub fn data_dir() -> PathBuf {
    static CACHE: OnceLock<PathBuf> = OnceLock::new();
    CACHE.get_or_init(resolve_data_dir).clone()
}

/// 实际解析可写数据目录（结果由 [`data_dir`] 缓存，进程内只探测一次）。
fn resolve_data_dir() -> PathBuf {
    // MSIX 全信任应用里 SHGetKnownFolderPath 会返回虚拟化路径，
    // 目录能建但不一定能写文件。因此每个候选都做「真写一次」验证。
    if let Some(la) = local_appdata_win32() {
        let d = la.join("ZZZ PrtSc");
        if verify_writable(&d) {
            return d;
        }
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        if !la.is_empty() {
            let d = PathBuf::from(la).join("ZZZ PrtSc");
            if verify_writable(&d) {
                return d;
            }
        }
    }
    // 最终兜底：%APPDATA% 或 用户目录
    if let Ok(ro) = std::env::var("APPDATA") {
        if !ro.is_empty() {
            let d = PathBuf::from(ro).join("ZZZ PrtSc");
            if verify_writable(&d) {
                return d;
            }
        }
    }
    if let Ok(up) = std::env::var("USERPROFILE") {
        if !up.is_empty() {
            let d = PathBuf::from(up).join("ZZZ PrtSc");
            if verify_writable(&d) {
                return d;
            }
        }
    }
    std::env::temp_dir().join("ZZZ PrtSc")
}

/// 建目录并真实写一个探针文件，确认可写。
fn verify_writable(dir: &PathBuf) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".write_probe");
    match std::fs::write(&probe, b"1") {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 通过 COM（SHGetKnownFolderPath）取 %LOCALAPPDATA% 的真实路径。
#[cfg(target_os = "windows")]
fn local_appdata_win32() -> Option<PathBuf> {
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    // FOLDERID_LocalAppData = {F1B32785-6FBA-4FCF-9D55-7B8E7F157091}
    const FOLDERID_LOCALAPPDATA: Guid = Guid {
        data1: 0xF1B32785,
        data2: 0x6FBA,
        data3: 0x4FCF,
        data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
    };
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dwflags: u32,
            htoken: isize,
            ppszpath: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(p: *mut std::ffi::c_void);
    }
    // SAFETY: 系统时间/文件 FFI：缓冲区与结构体按 ABI 布局，作用域已最小化
    unsafe {
        let mut out: *mut u16 = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_LOCALAPPDATA, 0, 0, &mut out);
        if hr != 0 || out.is_null() {
            return None;
        }
        // 转宽字符串到 String
        let mut len = 0usize;
        while *out.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(out, len);
        let s = String::from_utf16_lossy(slice);
        CoTaskMemFree(out as *mut std::ffi::c_void);
        if s.is_empty() {
            None
        } else {
            Some(PathBuf::from(s))
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn local_appdata_win32() -> Option<PathBuf> {
    None
}

/// 取用户「图片」目录（FOLDERID_Pictures）。用于默认截图保存路径，
/// 与原 Python 版 `Path.home()/Pictures/Screenshots` 保持一致。
#[cfg(target_os = "windows")]
pub fn pictures_dir() -> PathBuf {
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }
    // FOLDERID_Pictures = {33E28130-4E1E-4676-835A-98395C3BC3BB}
    const FOLDERID_PICTURES: Guid = Guid {
        data1: 0x33E28130,
        data2: 0x4E1E,
        data3: 0x4676,
        data4: [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB],
    };
    #[link(name = "shell32")]
    extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dwflags: u32,
            htoken: isize,
            ppszpath: *mut *mut u16,
        ) -> i32;
    }
    #[link(name = "ole32")]
    extern "system" {
        fn CoTaskMemFree(p: *mut std::ffi::c_void);
    }
    // SAFETY: 系统时间/文件 FFI：缓冲区与结构体按 ABI 布局，作用域已最小化
    unsafe {
        let mut out: *mut u16 = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_PICTURES, 0, 0, &mut out);
        if hr != 0 || out.is_null() {
            // 取不到就退回 用户目录\Pictures
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            return PathBuf::from(home).join("Pictures");
        }
        let mut len = 0usize;
        while *out.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(out, len);
        let s = String::from_utf16_lossy(slice);
        CoTaskMemFree(out as *mut std::ffi::c_void);
        if s.is_empty() {
            let home = std::env::var("USERPROFILE").unwrap_or_default();
            PathBuf::from(home).join("Pictures")
        } else {
            PathBuf::from(s)
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub fn pictures_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join("Pictures")
}

fn file() -> &'static std::sync::Mutex<Option<std::fs::File>> {
    LOG_FILE.get_or_init(|| {
        let path = data_dir().join("zzz_prtsc.log");
        // 简单轮转：超过 4MB 就滚到 .1（只保留一份历史），避免日志无限增长
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 4 * 1024 * 1024 {
                let bak = path.with_extension("log.1");
                let _ = std::fs::remove_file(&bak);
                let _ = std::fs::rename(&path, &bak);
            }
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok();
        std::sync::Mutex::new(f)
    })
}

/// 本地时间（固定 UTC+8，含毫秒）。文件名/回放时间戳统一用它：
/// 既避免 UTC 偏移导致文件名时间比实际早 8 小时，也避免同秒截图互相覆盖。
pub struct Civil {
    pub y: i64,
    pub m: i64,
    pub d: i64,
    pub hh: i64,
    pub mm: i64,
    pub ss: i64,
    pub ms: u32,
}

pub fn now_local() -> Civil {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    // 本地时间偏移（东八区）；只用于时间显示与文件名，不依赖 libc/tz crate
    let local = d.as_secs() + 8 * 3600;
    let days = local / 86400;
    let rem = local % 86400;
    let (y, m, day) = civil_from_days(days as i64);
    Civil {
        y,
        m,
        d: day,
        hh: (rem / 3600) as i64,
        mm: ((rem % 3600) / 60) as i64,
        ss: (rem % 60) as i64,
        ms: d.subsec_millis(),
    }
}

fn stamp() -> String {
    let c = now_local();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        c.y, c.m, c.d, c.hh, c.mm, c.ss, c.ms
    )
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

pub fn log(level: &str, msg: &str) {
    let line = format!("[{}] [{}] {}\n", stamp(), level, msg);
    if let Ok(mut guard) = file().lock() {
        if let Some(f) = guard.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    }
    #[cfg(debug_assertions)]
    eprintln!("{}", line.trim_end());
}

pub fn info(msg: &str) {
    log("INFO", msg);
}
pub fn warn(msg: &str) {
    log("WARN", msg);
}
pub fn error(msg: &str) {
    log("ERROR", msg);
}
