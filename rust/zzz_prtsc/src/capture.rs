//! 截图 / 剪贴板 / 连拍 / 即时回放，全部在独立工作线程执行，UI 线程零阻塞。
//!
//! 即时回放的核心语义（v2.0.1 修正）：
//!   1. 缓冲区按**墙钟时间**滚动 —— 只保留「最近 N 秒」内真实抓到的帧，N 秒前的画面直接丢弃；
//!   2. 保存时按用户设定的 fps 对这段真实时间窗**重采样**（缺帧就重复最近的一帧），
//!      所以输出时长 == 设定秒数，播放速度 == 真实速度。抓不到目标帧率时画面会卡顿，
//!      但绝不会再出现「3 秒设置 → 输出 6 秒内容加速播放」。
//!   3. 抓屏用复用的 GDI 对象 + 零分配像素转换，编码走 JPEG，尽量把实际帧率拉高。
use crate::hwrec;
use crate::settings::Settings;
use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgb, RgbImage};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{GlobalFree, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Ole::CF_DIB;
use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;

const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const SM_XVIRTUALSCREEN: i32 = 76;
const SM_YVIRTUALSCREEN: i32 = 77;
/// 回放缓冲内存上限（超出时丢最旧的帧，UI 会显示实际缓存秒数）
const REPLAY_MEMORY_BUDGET: usize = 256 * 1024 * 1024;
/// JPEG 质量：回放帧只是中间产物，78 已经看不出损失，再高只会拖慢帧率
const REPLAY_JPEG_QUALITY: u8 = 78;

/// 只截取主显示器（不是 Windows PrintScreen 的全部显示器）。
/// 主显示器坐标为负数时也能正确抓取。
fn primary_monitor_rect() -> RECT {
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    unsafe {
        let monitor = MonitorFromWindow(std::ptr::null_mut(), MONITOR_DEFAULTTOPRIMARY);
        if !monitor.is_null() {
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                return info.rcMonitor;
            }
        }
    }
    // 兜底：虚拟屏左上角 + 主屏尺寸
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureCommand {
    Screenshot,
    Burst,
    StartReplay,
    StopReplay,
    SaveReplay,
}

#[derive(Debug, Clone)]
pub enum CaptureEvent {
    Done {
        kind: &'static str,
        detail: String,
    },
    Progress {
        current: u32,
        total: u32,
    },
    /// 通用状态文本（编码中、缓存已满等）
    Status(String),
    /// 回放缓存实时状态：已缓存毫秒 / 目标毫秒 / 实测抓屏帧率 / 编码管线名
    ReplayState {
        buffered_ms: u32,
        target_ms: u32,
        fps: f32,
        label: String,
    },
    Error(String),
}

/// 复用 GDI 对象的抓屏器：每帧只做一次 BitBlt。
/// 位图用 CreateDIBSection 建，像素直接落在我们自己的内存里 ——
/// 省掉了旧实现每帧 GetDIBits 的第二次整屏拷贝（1080p 约省 10~20ms）。
struct Grabber {
    screen_dc: *mut core::ffi::c_void,
    mem_dc: *mut core::ffi::c_void,
    bmp: *mut core::ffi::c_void,
    old: *mut core::ffi::c_void,
    bits: *mut u8,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

// 句柄只在创建它的线程里使用（工作线程独占），跨线程传递时不存在并发访问。
// SAFETY: 句柄只在创建它的工作线程内使用，单线程独占，跨线程传递不存在并发访问
unsafe impl Send for Grabber {}

impl Grabber {
    fn new() -> Result<Self, String> {
        // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
        unsafe {
            let rect = primary_monitor_rect();
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w <= 0 || h <= 0 {
                return Err("无法获取主显示器尺寸".into());
            }
            let screen_dc = GetDC(std::ptr::null_mut());
            if screen_dc.is_null() {
                return Err("GetDC 失败".into());
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                return Err("创建内存 DC 失败".into());
            }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // 负值 = 自顶向下，像素行序与屏幕一致
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(
                mem_dc,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            );
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                DeleteDC(mem_dc);
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                return Err("创建 DIB 位图失败".into());
            }
            let old = SelectObject(mem_dc, bmp);
            Ok(Self {
                screen_dc,
                mem_dc,
                bmp,
                old,
                bits: bits as *mut u8,
                left: rect.left,
                top: rect.top,
                width: w as u32,
                height: h as u32,
            })
        }
    }

    /// 抓一帧到 DIB 内存（自顶向下 BGRA）。
    /// 不用 CAPTUREBLT：它会把整屏合成再做一次拷贝，实测慢 3 倍以上；
    /// 代价是极少数分层窗口（部分覆盖层）可能不被抓进来。
    fn capture(&mut self) -> Result<(), String> {
        // 屏幕分辨率/位置变化时让上层重建抓屏器（否则 BitBlt 仍会“成功”，但抓到的是错尺寸/裁剪画面）
        let r = primary_monitor_rect();
        if r.left != self.left
            || r.top != self.top
            || (r.right - r.left) as u32 != self.width
            || (r.bottom - r.top) as u32 != self.height
        {
            return Err("屏幕分辨率变化，重建抓屏器".into());
        }
        // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
        unsafe {
            let ok = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                self.screen_dc,
                self.left,
                self.top,
                SRCCOPY,
            );
            if ok == 0 {
                return Err("BitBlt 抓屏失败".into());
            }
        }
        Ok(())
    }

    fn buffer(&self) -> &[u8] {
        // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
        unsafe {
            std::slice::from_raw_parts(self.bits, self.width as usize * self.height as usize * 4)
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
        unsafe {
            SelectObject(self.mem_dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.mem_dc);
            ReleaseDC(std::ptr::null_mut(), self.screen_dc);
        }
    }
}

/// 把 BGRA 转 RGB 并按需降采样，再编成 JPEG。
/// 复用内部缓冲，稳态下每帧只分配输出 Vec。
struct RgbEncoder {
    src_w: u32,
    src_h: u32,
    width: u32,
    height: u32,
    xr: Vec<(u32, u32)>,
    yr: Vec<(u32, u32)>,
    rgb: Vec<u8>,
    quality: u8,
}

impl RgbEncoder {
    /// max_height = 0 表示原画；否则按比例缩到该高度（并保证偶数边长，libx264 yuv420p 需要）
    fn new(src_w: u32, src_h: u32, max_height: u32, quality: u8) -> Self {
        let (mut w, mut h) = (src_w, src_h);
        if max_height > 0 && src_h > max_height {
            let scale = max_height as f32 / src_h as f32;
            w = ((src_w as f32 * scale).round() as u32).max(2);
            h = max_height;
        }
        // 偶数边长
        w = (w & !1).max(2);
        h = (h & !1).max(2);
        let xr = axis_ranges(src_w, w);
        let yr = axis_ranges(src_h, h);
        Self {
            src_w,
            src_h,
            width: w,
            height: h,
            xr,
            yr,
            rgb: vec![0u8; (w as usize) * (h as usize) * 3],
            quality,
        }
    }

    fn encode(&mut self, bgra: &[u8]) -> Result<Vec<u8>, String> {
        if bgra.len() != (self.src_w as usize) * (self.src_h as usize) * 4 {
            return Err("屏幕分辨率变化，请重新开始缓存".into());
        }
        if self.width == self.src_w && self.height == self.src_h {
            // 原画：直接交换 B/R，逐像素写进定长缓冲
            let n = (self.src_w as usize) * (self.src_h as usize);
            for i in 0..n {
                let s = i * 4;
                let d = i * 3;
                self.rgb[d] = bgra[s + 2];
                self.rgb[d + 1] = bgra[s + 1];
                self.rgb[d + 2] = bgra[s];
            }
        } else {
            // 区域平均降采样：只遍历目标像素，读源区域
            let src_w = self.src_w as usize;
            let mut o = 0usize;
            for &(y0, y1) in &self.yr {
                for &(x0, x1) in &self.xr {
                    let (mut r, mut g, mut b, mut c) = (0u32, 0u32, 0u32, 0u32);
                    for y in y0..y1 {
                        let row = (y as usize) * src_w * 4;
                        for x in x0..x1 {
                            let p = row + (x as usize) * 4;
                            b += bgra[p] as u32;
                            g += bgra[p + 1] as u32;
                            r += bgra[p + 2] as u32;
                            c += 1;
                        }
                    }
                    let c = c.max(1);
                    self.rgb[o] = (r / c) as u8;
                    self.rgb[o + 1] = (g / c) as u8;
                    self.rgb[o + 2] = (b / c) as u8;
                    o += 3;
                }
            }
        }
        let mut out: Vec<u8> = Vec::with_capacity(self.rgb.len() / 6);
        let mut enc = JpegEncoder::new_with_quality(&mut out, self.quality);
        enc.encode(
            &self.rgb,
            self.width,
            self.height,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// 目标轴上每个像素对应的源区间 [start, end)
fn axis_ranges(src: u32, dst: u32) -> Vec<(u32, u32)> {
    (0..dst)
        .map(|i| {
            let a = (i as u64 * src as u64 / dst as u64) as u32;
            let b = ((i as u64 + 1) * src as u64).div_ceil(dst as u64) as u32;
            (a, b.max(a + 1).min(src))
        })
        .collect()
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 自顶向下的 BGRA 像素
    pub bgra: Vec<u8>,
}

/// 单帧抓取（截图/连拍用；回放走 Grabber 复用路径）
pub fn capture_frame() -> Result<Frame, String> {
    let mut g = Grabber::new()?;
    g.capture()?;
    let bgra = g.buffer().to_vec();
    Ok(Frame {
        width: g.width,
        height: g.height,
        bgra,
    })
}

impl Frame {
    pub fn rgb_image(&self) -> Result<RgbImage, String> {
        let mut rgb = vec![0u8; self.bgra.len() / 4 * 3];
        for (px, out) in self
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rgb.as_chunks_mut::<3>().0.iter_mut())
        {
            out[0] = px[2];
            out[1] = px[1];
            out[2] = px[0];
        }
        ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(self.width, self.height, rgb)
            .ok_or_else(|| "图像缓冲区尺寸与画布不符".to_string())
    }

    pub fn save_png(&self, path: &PathBuf) -> Result<(), String> {
        self.rgb_image()?.save(path).map_err(|e| e.to_string())
    }
}

pub fn set_clipboard(frame: &Frame) -> Result<(), String> {
    let row = (frame.width as usize * 4).div_ceil(4) * 4;
    let size = 40 + row * frame.height as usize;
    let mut dib = vec![0u8; size];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(frame.width as i32).to_le_bytes());
    // CF_DIB 要求自底向上
    dib[8..12].copy_from_slice(&(frame.height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&((row * frame.height as usize) as u32).to_le_bytes());
    for y in 0..frame.height as usize {
        let src = (frame.height as usize - 1 - y) * (frame.width as usize * 4);
        let dst = 40 + y * row;
        dib[dst..dst + frame.width as usize * 4]
            .copy_from_slice(&frame.bgra[src..src + frame.width as usize * 4]);
    }

    let mut opened = false;
    for _ in 0..20 {
        // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return Err("OpenClipboard 超时（剪贴板被其他程序占用）".into());
    }
    // SAFETY: GDI/剪贴板 FFI：句柄、DIB 缓冲区与尺寸在调用前已创建并校验，作用域已最小化
    unsafe {
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, size);
        if mem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc 失败".into());
        }
        let ptr = GlobalLock(mem) as *mut u8;
        if ptr.is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return Err("GlobalLock 失败".into());
        }
        std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, size);
        GlobalUnlock(mem);
        let ok = SetClipboardData(CF_DIB.into(), mem);
        if ok.is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return Err("SetClipboardData 失败".into());
        }
        CloseClipboard();
    }
    Ok(())
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("创建目录失败: {e}"))
}

/// 文件名时间戳：本地时间（东八区）+ 毫秒，避免同秒覆盖
pub(crate) fn timestamp() -> String {
    let c = crate::log::now_local();
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}-{:03}",
        c.y, c.m, c.d, c.hh, c.mm, c.ss, c.ms
    )
}

struct RFrame {
    ts: Instant,
    jpeg: Arc<Vec<u8>>,
}

/// 墙钟时间窗滚动缓冲：只保留最近 window 内真实抓到的帧
struct ReplayBuffer {
    frames: VecDeque<RFrame>,
    bytes: usize,
    width: u32,
    height: u32,
}

impl ReplayBuffer {
    fn new() -> Self {
        Self {
            frames: VecDeque::new(),
            bytes: 0,
            width: 0,
            height: 0,
        }
    }

    /// 多线程编码会让帧乱序到达，这里按抓取时间戳插入，保证缓冲内始终按时间升序
    fn push(&mut self, ts: Instant, jpeg: Vec<u8>, w: u32, h: u32, window: Duration) {
        self.width = w;
        self.height = h;
        self.bytes += jpeg.len();
        let pos = self
            .frames
            .iter()
            .rposition(|f| f.ts <= ts)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.frames.insert(
            pos,
            RFrame {
                ts,
                jpeg: Arc::new(jpeg),
            },
        );
        self.trim(Instant::now(), window);
    }

    /// 按时间窗 + 内存预算丢最旧的帧（至少留 1 帧）
    fn trim(&mut self, now: Instant, window: Duration) {
        while self.frames.len() > 1 {
            let expired = self
                .frames
                .front()
                .map(|f| now.duration_since(f.ts) > window)
                .unwrap_or(false);
            if !expired && self.bytes <= REPLAY_MEMORY_BUDGET {
                break;
            }
            if let Some(f) = self.frames.pop_front() {
                self.bytes = self.bytes.saturating_sub(f.jpeg.len());
            }
        }
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }

    fn span(&self) -> Duration {
        match (self.frames.front(), self.frames.back()) {
            (Some(a), Some(b)) => b.ts.duration_since(a.ts),
            _ => Duration::ZERO,
        }
    }
}

/// 重采样结果：帧序列 + 实际时长（秒）。
type Sampled = (Vec<Arc<Vec<u8>>>, f32);

/// 从时间窗里按目标 fps 重采样出正好 N 帧（缺帧重复最近一帧）。
/// 返回 (帧序列, 实际时长秒)。
fn sample_frames(buf: &ReplayBuffer, seconds: f32, fps: u32) -> Result<Sampled, String> {
    let first = buf.frames.front().ok_or("回放缓存为空")?;
    let last = buf.frames.back().ok_or("回放缓存为空")?;
    let fps = fps.clamp(1, 120);
    let span = last.ts.duration_since(first.ts).as_secs_f32();
    if buf.frames.len() < 2 || span <= 0.001 {
        // 只有一帧：复制两帧，输出最短合法视频
        let f = first.jpeg.clone();
        return Ok((vec![f.clone(), f], 2.0 / fps as f32));
    }
    let out_secs = seconds.clamp(0.2, 30.0).min(span);
    let n = ((out_secs * fps as f32).round() as usize).max(2);
    // 窗口右端对齐到最新帧：最新一帧就是视频的最后一帧
    let step = 1.0 / fps as f32;
    let t0 = last
        .ts
        .checked_sub(Duration::from_secs_f32((n - 1) as f32 * step))
        .unwrap_or(first.ts);
    let mut out = Vec::with_capacity(n);
    let mut idx = 0usize;
    for i in 0..n {
        let t = t0 + Duration::from_secs_f32(i as f32 * step);
        while idx + 1 < buf.frames.len() && buf.frames[idx + 1].ts <= t {
            idx += 1;
        }
        out.push(buf.frames[idx].jpeg.clone());
    }
    Ok((out, n as f32 * step))
}

struct ReplayRunning {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub struct CaptureWorker {
    cmd_rx: Receiver<CaptureCommand>,
    event_tx: Sender<CaptureEvent>,
    settings: Arc<RwLock<Settings>>,
    replay: Arc<Mutex<ReplayBuffer>>,
    replay_running: Option<ReplayRunning>,
    saving: Arc<AtomicBool>,
    /// 硬件编码回放器（GPU 抓屏 + NVENC/QSV/AMF），没装 ffmpeg 或管线不可用时为 None
    hw: hwrec::SharedRecorder,
}

impl CaptureWorker {
    fn snap(&self) -> Settings {
        self.settings.read().map(|s| s.clone()).unwrap_or_default()
    }

    fn emit(&self, e: CaptureEvent) {
        let _ = self.event_tx.send(e);
    }

    fn take_shot(&self, folder: &str, prefix: &str) -> Result<PathBuf, String> {
        let frame = capture_frame()?;
        let _ = set_clipboard(&frame);
        let dir = PathBuf::from(folder);
        ensure_dir(&dir)?;
        let path = dir.join(format!("{prefix}_{}.png", timestamp()));
        frame.save_png(&path)?;
        Ok(path)
    }

    fn do_burst(&self) {
        // 张数 = 时长(秒) × 频率(张/秒)，间隔 = 1000/频率 毫秒
        let s = self.snap();
        let duration = s.burst_duration.clamp(3.0, 10.0);
        let fps = s.burst_fps.clamp(3, 10);
        let total = ((duration * fps as f32).round() as u32).clamp(1, 100);
        let interval = (1000.0 / fps as f32).round().max(1.0) as u32;
        for i in 0..total {
            let start = Instant::now();
            match self.take_shot(&s.burst_folder(), &format!("burst{:02}", i + 1)) {
                Ok(_) => self.emit(CaptureEvent::Progress {
                    current: i + 1,
                    total,
                }),
                Err(e) => self.emit(CaptureEvent::Error(format!("连拍第 {} 帧失败: {e}", i + 1))),
            }
            let elapsed = start.elapsed().as_millis() as u32;
            if elapsed < interval {
                thread::sleep(Duration::from_millis((interval - elapsed) as u64));
            }
            // 连拍期间允许热键再次触发单张截图；StopReplay 仅用于回放
            if let Ok(CaptureCommand::Screenshot) = self.cmd_rx.try_recv() {
                let _ = self.take_shot(&s.screenshot_folder(), "shot");
            }
        }
        self.emit(CaptureEvent::Done {
            kind: "连拍",
            detail: format!("{total} 张"),
        });
    }

    /// 进入即时回放：后台线程持续抓屏，只滚动保留最近 N 秒（墙钟）。
    fn start_replay(&mut self) {
        if self.replay_running.is_some() {
            return;
        }
        let s = self.snap();
        if let Ok(mut b) = self.replay.lock() {
            b.clear();
        }
        let buffer = self.replay.clone();
        let settings = self.settings.clone();
        let tx = self.event_tx.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let hw = self.hw.clone();
        let handle =
            thread::spawn(move || replay_loop(buffer, settings, tx, stop_thread, hw, false));
        self.replay_running = Some(ReplayRunning { stop, handle });
        self.emit(CaptureEvent::Status(format!(
            "缓存中 · 只保留最近 {:.0} 秒",
            s.replay_seconds
        )));
    }

    fn stop_replay(&mut self) {
        if let Some(r) = self.replay_running.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = r.handle.join();
        }
    }

    fn save_replay(&self) {
        if self.saving.swap(true, Ordering::AcqRel) {
            self.emit(CaptureEvent::Error("上一段回放还在编码，请稍候".into()));
            return;
        }
        let s = self.snap();
        // 硬件编码路径：分片本身就是 H.264，直接无损拼接，不需要重新编码
        let hw_active = self.hw.lock().map(|g| g.is_some()).unwrap_or(false);
        if hw_active {
            self.emit(CaptureEvent::Status(format!(
                "正在拼接最近 {:.0} 秒",
                s.replay_seconds
            )));
            let tx = self.event_tx.clone();
            let flag = self.saving.clone();
            let shared = self.hw.clone();
            let folder = s.replay_folder();
            let secs = s.replay_seconds;
            thread::spawn(move || {
                let result = {
                    let mut g = match shared.lock() {
                        Ok(g) => g,
                        Err(_) => {
                            flag.store(false, Ordering::Release);
                            let _ = tx.send(CaptureEvent::Error("回放缓冲不可用".into()));
                            return;
                        }
                    };
                    match g.as_mut() {
                        Some(rec) => rec.save(secs, &PathBuf::from(&folder)),
                        None => Err("回放缓存为空，请先开始缓存".into()),
                    }
                };
                flag.store(false, Ordering::Release);
                let _ = match result {
                    Ok(detail) => tx.send(CaptureEvent::Done {
                        kind: "即时回放",
                        detail,
                    }),
                    Err(e) => tx.send(CaptureEvent::Error(e)),
                };
            });
            return;
        }
        let fps = s.replay_fps.clamp(1, 120);
        let sampled = {
            let b = match self.replay.lock() {
                Ok(b) => b,
                Err(_) => {
                    self.saving.store(false, Ordering::Release);
                    self.emit(CaptureEvent::Error("回放缓冲不可用".into()));
                    return;
                }
            };
            if b.frames.is_empty() {
                self.saving.store(false, Ordering::Release);
                self.emit(CaptureEvent::Error("回放缓存为空，请先开始缓存".into()));
                return;
            }
            sample_frames(&b, s.replay_seconds, fps)
        };
        let (frames, secs) = match sampled {
            Ok(v) => v,
            Err(e) => {
                self.saving.store(false, Ordering::Release);
                self.emit(CaptureEvent::Error(e));
                return;
            }
        };
        let (w, h) = self
            .replay
            .lock()
            .map(|b| (b.width, b.height))
            .unwrap_or((0, 0));
        self.emit(CaptureEvent::Status(format!(
            "正在编码 {:.1} 秒 / {} 帧",
            secs,
            frames.len()
        )));
        // 编码放到独立线程：不阻塞停止缓存、截图等命令
        let tx = self.event_tx.clone();
        let flag = self.saving.clone();
        let folder = s.replay_folder();
        thread::spawn(move || {
            let result = write_replay(&folder, &frames, fps, w, h);
            flag.store(false, Ordering::Release);
            let _ = match result {
                Ok(detail) => tx.send(CaptureEvent::Done {
                    kind: "即时回放",
                    detail,
                }),
                Err(e) => tx.send(CaptureEvent::Error(e)),
            };
        });
    }

    fn run(&mut self) {
        while let Ok(cmd) = self.cmd_rx.recv() {
            match cmd {
                CaptureCommand::Screenshot => {
                    match self.take_shot(&self.snap().screenshot_folder(), "shot") {
                        Ok(p) => self.emit(CaptureEvent::Done {
                            kind: "截图",
                            detail: p.to_string_lossy().into_owned(),
                        }),
                        Err(e) => self.emit(CaptureEvent::Error(e)),
                    }
                }
                CaptureCommand::Burst => self.do_burst(),
                CaptureCommand::StartReplay => self.start_replay(),
                CaptureCommand::StopReplay => self.stop_replay(),
                CaptureCommand::SaveReplay => self.save_replay(),
            }
        }
        self.stop_replay();
    }
}

pub fn spawn(
    settings: Arc<RwLock<Settings>>,
) -> (
    Sender<CaptureCommand>,
    Receiver<CaptureEvent>,
    JoinHandle<()>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let mut worker = CaptureWorker {
        cmd_rx,
        event_tx,
        settings,
        replay: Arc::new(Mutex::new(ReplayBuffer::new())),
        replay_running: None,
        saving: Arc::new(AtomicBool::new(false)),
        hw: hwrec::shared(),
    };
    let handle = thread::spawn(move || worker.run());
    (cmd_tx, event_rx, handle)
}

/// 编码任务：抓屏线程把原始 BGRA 丢进队列，编码线程池并行 JPEG
struct EncodeJob {
    ts: Instant,
    raw: Vec<u8>,
}

struct EncodedFrame {
    ts: Instant,
    jpeg: Vec<u8>,
    w: u32,
    h: u32,
    /// 原始缓冲回传给抓屏线程复用，避免每帧 8MB 反复分配
    raw: Vec<u8>,
}

/// 并行 JPEG 编码池。
/// 单线程 JPEG 在 1080p 上约 87ms/帧（≈11fps），根本喂不满 30fps；
/// 拆到 N 个线程后总吞吐按 N 倍算，抓屏侧再快也不会被编码卡死。
struct EncodePool {
    tx: mpsc::SyncSender<EncodeJob>,
    rx: Receiver<EncodedFrame>,
}

/// 编码线程数：留一半 CPU 给游戏，最少 2 最多 4
fn encode_threads() -> usize {
    let cores = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cores / 2).clamp(2, 4)
}

impl EncodePool {
    fn new(src_w: u32, src_h: u32, max_h: u32, threads: usize) -> Self {
        let (jtx, jrx) = mpsc::sync_channel::<EncodeJob>(threads.max(1));
        let (rtx, rrx) = mpsc::channel::<EncodedFrame>();
        let jrx = Arc::new(Mutex::new(jrx));
        for _ in 0..threads {
            let jrx = Arc::clone(&jrx);
            let rtx = rtx.clone();
            thread::spawn(move || {
                let mut enc = RgbEncoder::new(src_w, src_h, max_h, REPLAY_JPEG_QUALITY);
                loop {
                    let job = {
                        let guard = match jrx.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        match guard.recv() {
                            Ok(j) => j,
                            Err(_) => return,
                        }
                    };
                    match enc.encode(&job.raw) {
                        Ok(jpeg) => {
                            let _ = rtx.send(EncodedFrame {
                                ts: job.ts,
                                jpeg,
                                w: enc.width,
                                h: enc.height,
                                raw: job.raw,
                            });
                        }
                        Err(_) => {
                            // 编码失败（如分辨率变化）直接丢这一帧，别把空帧塞进缓冲
                            let _ = rtx.send(EncodedFrame {
                                ts: job.ts,
                                jpeg: Vec::new(),
                                w: 0,
                                h: 0,
                                raw: job.raw,
                            });
                        }
                    }
                }
            });
        }
        Self { tx: jtx, rx: rrx }
    }
}

/// 回放采集循环：每轮重读设置，运行中改时长/帧率/画质立即生效。
fn replay_loop(
    buffer: Arc<Mutex<ReplayBuffer>>,
    settings: Arc<RwLock<Settings>>,
    tx: Sender<CaptureEvent>,
    stop: Arc<AtomicBool>,
    hw: hwrec::SharedRecorder,
    keep_on_stop: bool,
) {
    // 优先走硬件编码管线：GPU 抓屏 + NVENC/QSV/AMF，CPU 占用个位数，不跟游戏抢 3D 性能。
    // 只有「装不到 ffmpeg」或「所有管线都跑不出片」时才回落到下面的 JPEG 方案。
    let fps0 = settings
        .read()
        .map(|s| s.replay_fps.clamp(1, 120))
        .unwrap_or(30);
    if !hwrec::has_cache() {
        let _ = tx.send(CaptureEvent::Status(
            "正在检测硬件编码器（首次约 10 秒）…".into(),
        ));
    }
    if let Some(cap) = hwrec::detect(fps0) {
        if hw_loop(&cap, &hw, &settings, &tx, &stop, keep_on_stop) {
            return;
        }
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let _ = tx.send(CaptureEvent::Status(
            "硬件编码不可用，已切换到兼容模式".into(),
        ));
    }
    let mut grab = match Grabber::new() {
        Ok(g) => g,
        Err(e) => {
            let _ = tx.send(CaptureEvent::Error(format!("回放启动失败: {e}")));
            return;
        }
    };
    let mut fps = 0u32;
    let mut max_h = u32::MAX;
    let mut pool: Option<EncodePool> = None;
    let mut free: Vec<Vec<u8>> = Vec::new();
    let mut captured = 0u32;
    let mut last_report = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let (cur_fps, secs, cur_h) = settings
            .read()
            .map(|s| {
                (
                    s.replay_fps.clamp(1, 120),
                    s.replay_seconds.clamp(1.0, 30.0),
                    s.replay_max_height,
                )
            })
            .unwrap_or((30, 6.0, 1080));
        if pool.is_none() || cur_fps != fps || cur_h != max_h {
            let h_changed = cur_h != max_h;
            fps = cur_fps;
            max_h = cur_h;
            pool = Some(EncodePool::new(
                grab.width,
                grab.height,
                max_h,
                encode_threads(),
            ));
            free.clear();
            // 画质档位变了 → 帧尺寸变了，旧帧不能再留在缓冲里（否则编码器会报错）
            if h_changed {
                if let Ok(mut b) = buffer.lock() {
                    b.clear();
                }
            }
        }
        let window = Duration::from_secs_f32(secs);
        let t0 = Instant::now();

        if grab.capture().is_ok() {
            let mut raw = free.pop().unwrap_or_else(|| vec![0u8; grab.buffer().len()]);
            if raw.len() == grab.buffer().len() {
                raw.copy_from_slice(grab.buffer());
                let ts = Instant::now();
                // 队列满时阻塞（最多等一帧编码时间），避免原始帧无限堆积吃内存
                if let Some(p) = pool.as_ref() {
                    if p.tx.send(EncodeJob { ts, raw }).is_ok() {
                        captured += 1;
                    }
                }
            }
        } else if let Ok(g) = Grabber::new() {
            // 分辨率变化/显示切换：重建抓屏器与编码池
            // 旧帧尺寸和新帧不同，混在一起会让编码器（ffmpeg）直接报错，所以清空缓冲
            grab = g;
            pool = None;
            free.clear();
            if let Ok(mut b) = buffer.lock() {
                b.clear();
            }
        }

        // 收编码结果（多线程可能乱序，push 里按时间戳插入）
        let mut got: Vec<EncodedFrame> = Vec::new();
        if let Some(p) = pool.as_ref() {
            while let Ok(r) = p.rx.try_recv() {
                got.push(r);
            }
        }
        for r in got {
            if r.w > 0 {
                if let Ok(mut b) = buffer.lock() {
                    b.push(r.ts, r.jpeg, r.w, r.h, window);
                }
            }
            if free.len() < 8 {
                free.push(r.raw);
            }
        }

        let since = last_report.elapsed();
        if since >= Duration::from_millis(400) {
            let reported_fps = captured as f32 / since.as_secs_f32();
            captured = 0;
            last_report = Instant::now();
            let buffered = buffer.lock().map(|b| b.span()).unwrap_or(Duration::ZERO);
            let _ = tx.send(CaptureEvent::ReplayState {
                buffered_ms: buffered.as_millis().min(u32::MAX as u128) as u32,
                target_ms: (secs * 1000.0) as u32,
                fps: reported_fps,
                label: String::new(),
            });
        }
        // 目标帧率节奏；抓屏+入队已经超时就立刻下一轮，不额外等待
        let interval = Duration::from_secs_f32(1.0 / fps as f32);
        let elapsed = t0.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
    let _ = tx.send(CaptureEvent::ReplayState {
        buffered_ms: 0,
        target_ms: 0,
        fps: 0.0,
        label: String::new(),
    });
}

/// 硬件编码回放循环。返回 true 表示已经处理完（用户停止 / 正常退出）；
/// 返回 false 表示这条路走不通，调用方应回落到 JPEG 方案。
fn hw_loop(
    cap: &hwrec::Cap,
    hw: &hwrec::SharedRecorder,
    settings: &Arc<RwLock<Settings>>,
    tx: &Sender<CaptureEvent>,
    stop: &Arc<AtomicBool>,
    keep_on_stop: bool,
) -> bool {
    let read = || {
        settings
            .read()
            .map(|s| {
                (
                    s.replay_fps.clamp(1, 120),
                    s.replay_seconds.clamp(1.0, 30.0),
                    s.replay_max_height,
                )
            })
            .unwrap_or((30, 6.0, 720))
    };
    let (mut fps, mut secs, mut max_h) = read();
    let rec = match hwrec::Recorder::start(cap, secs, fps, max_h) {
        Ok(r) => r,
        Err(e) => {
            hwrec::clear_cache();
            let _ = tx.send(CaptureEvent::Error(format!("回放启动失败: {e}")));
            return false;
        }
    };
    let label = rec.label.clone();
    let _ = tx.send(CaptureEvent::Status(format!("缓存中 · {label}")));
    if let Ok(mut g) = hw.lock() {
        *g = Some(rec);
    }
    let mut last_report = Instant::now();
    let mut ok = true;

    while !stop.load(Ordering::Relaxed) {
        let (cur_fps, cur_secs, cur_h) = read();
        // 帧率/时长/画质变了：换一段新的分片序列（旧缓冲的时长口径已经不对了）
        if cur_fps != fps || (cur_secs - secs).abs() > 0.01 || cur_h != max_h {
            fps = cur_fps;
            secs = cur_secs;
            max_h = cur_h;
            if let Ok(mut g) = hw.lock() {
                *g = None;
            }
            match hwrec::Recorder::start(cap, secs, fps, max_h) {
                Ok(r) => {
                    if let Ok(mut g) = hw.lock() {
                        *g = Some(r);
                    }
                }
                Err(e) => {
                    let _ = tx.send(CaptureEvent::Error(format!("回放重启失败: {e}")));
                    ok = false;
                    break;
                }
            }
        }
        // 环形缓冲维护 + 编码器存活检查
        {
            let mut g = match hw.lock() {
                Ok(g) => g,
                Err(_) => {
                    ok = false;
                    break;
                }
            };
            if let Some(r) = g.as_mut() {
                if !r.tick() {
                    g.take();
                    ok = false;
                }
            }
        }
        if !ok {
            hwrec::clear_cache();
            break;
        }
        if last_report.elapsed() >= Duration::from_millis(400) {
            last_report = Instant::now();
            let (buffered_ms, fps_now) = {
                let g = match hw.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        ok = false;
                        break;
                    }
                };
                match g.as_ref() {
                    Some(r) => (
                        r.buffered(secs).as_millis().min(u32::MAX as u128) as u32,
                        r.fps(),
                    ),
                    None => (0, 0.0),
                }
            };
            let _ = tx.send(CaptureEvent::ReplayState {
                buffered_ms,
                target_ms: (secs * 1000.0) as u32,
                fps: fps_now,
                label: label.clone(),
            });
        }
        thread::sleep(Duration::from_millis(200));
    }
    // keep_on_stop：调用方还要用这段缓存去落盘（CLI 测速），先别把编码器关了
    if !keep_on_stop {
        if let Ok(mut g) = hw.lock() {
            *g = None;
        }
    }
    let _ = tx.send(CaptureEvent::ReplayState {
        buffered_ms: 0,
        target_ms: 0,
        fps: 0.0,
        label: String::new(),
    });
    ok
}

/// 轻量命令行模式：带截图类参数时不打开 GUI，直接执行并退出，便于脚本调用与自动化自检。
/// 返回 true 表示已作为 CLI 处理完毕。
pub fn try_run_cli() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    let shot = has("--shot");
    let burst = has("--burst");
    let replay = has("--replay");
    let bench = has("--bench");
    if !(shot || burst || replay || bench) {
        return false;
    }
    let settings = Settings::load();
    let folder = settings.screenshot_folder();

    if shot {
        match capture_frame().and_then(|f| {
            let _ = set_clipboard(&f);
            let dir = PathBuf::from(&folder);
            ensure_dir(&dir)?;
            let p = dir.join(format!("shot_{}.png", timestamp()));
            f.save_png(&p)?;
            Ok(p)
        }) {
            Ok(p) => println!("SHOT {}", p.to_string_lossy()),
            Err(e) => eprintln!("ERR {e}"),
        }
    }
    if burst {
        let duration = settings.burst_duration.clamp(3.0, 10.0);
        let fps = settings.burst_fps.clamp(3, 10);
        let total = ((duration * fps as f32).round() as u32).clamp(1, 100);
        let interval = (1000.0 / fps as f32).round().max(1.0) as u32;
        let burst_dir = settings.burst_folder();
        for i in 0..total {
            let start = Instant::now();
            let _ = capture_frame().and_then(|f| {
                let _ = set_clipboard(&f);
                let dir = PathBuf::from(&burst_dir);
                ensure_dir(&dir)?;
                let p = dir.join(format!("burst{:02}_{}.png", i + 1, timestamp()));
                f.save_png(&p)?;
                Ok(p)
            });
            let el = start.elapsed().as_millis() as u32;
            if el < interval {
                thread::sleep(Duration::from_millis((interval - el) as u64));
            }
        }
        println!("BURST {total}");
    }
    if bench {
        match bench_capture(&settings) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("ERR {e}"),
        }
    }
    if replay {
        let secs = arg_num(&args, "--secs").unwrap_or(settings.replay_seconds as f64) as f32;
        let secs = secs.clamp(1.0, 30.0);
        let fps = settings.replay_fps.clamp(1, 120);
        match run_replay_cli(&settings, secs, fps) {
            Ok(d) => println!("{d}"),
            Err(e) => eprintln!("ERR {e}"),
        }
    }
    true
}

/// 无 GUI 跑一遍真实回放：缓存 secs 秒，再按 secs 秒/目标 fps 保存。
/// 输出会打印实测抓屏帧率与输出时长，用来验证「不再加速」。
fn run_replay_cli(settings: &Settings, secs: f32, fps: u32) -> Result<String, String> {
    let mut s = settings.clone();
    s.replay_seconds = secs;
    s.replay_fps = fps;
    let folder = s.replay_folder();
    let settings = Arc::new(RwLock::new(s));
    let buffer = Arc::new(Mutex::new(ReplayBuffer::new()));
    let (tx, rx) = mpsc::channel::<CaptureEvent>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let buf_thread = buffer.clone();
    let hw = hwrec::shared();
    let hw_thread = hw.clone();
    // 走 GUI 同一套采集循环（硬件编码优先，回落并行编码池），测到的帧率就是实际使用的帧率
    let handle =
        thread::spawn(move || replay_loop(buf_thread, settings, tx, stop_thread, hw_thread, true));

    // 冷启动时 replay_loop 会先同步探测编码器（首跑可能十几秒），固定 sleep(secs+0.5)
    // 会在采集还没开始时就把 stop 置位 → 必然报「回放缓存为空」。先等「编码器就绪 /
    // 首个 ReplayState(target>0)」再开始计时。
    let mut early: Vec<CaptureEvent> = Vec::new();
    let ready_deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < ready_deadline {
        let mut got = false;
        while let Ok(ev) = rx.try_recv() {
            if let CaptureEvent::ReplayState { target_ms, .. } = &ev {
                if *target_ms > 0 {
                    got = true;
                }
            }
            early.push(ev);
        }
        if got || hw.lock().map(|g| g.is_some()).unwrap_or(false) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    // 再攒 secs 秒（+0.5 余量）真实帧
    thread::sleep(Duration::from_secs_f32(secs + 0.5));
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();

    let mut reported = 0f32;
    let scan = |ev: &CaptureEvent, acc: &mut f32| {
        // 结束时会发一条 target_ms == 0 的归零状态，跳过它
        if let CaptureEvent::ReplayState {
            fps: f, target_ms, ..
        } = ev
        {
            if *target_ms > 0 {
                *acc = *f;
            }
        }
    };
    for ev in &early {
        scan(ev, &mut reported);
    }
    while let Ok(ev) = rx.try_recv() {
        scan(&ev, &mut reported);
    }

    // 硬件路径下 JPEG 缓冲是空的，先试分片拼接（必须在 sample_frames 之前判断）
    let hw_path = hw.lock().ok().and_then(|mut g| {
        g.as_mut().map(|r| {
            let label = r.label.clone();
            (r.save(secs, &PathBuf::from(&folder)), label)
        })
    });
    if let Some((res, label)) = hw_path {
        // 保存完就把编码器关掉（CLI 一次性的）
        if let Ok(mut g) = hw.lock() {
            g.take();
        }
        return match res {
            Ok(detail) => Ok(format!(
                "REPLAY-HW encoder={label} reported_fps={reported:.1} target_fps={fps} secs={secs} -> {detail}"
            )),
            Err(e) => Err(e),
        };
    }

    let b = buffer.lock().map_err(|_| "回放缓冲不可用".to_string())?;
    let captured = b.frames.len();
    let span = b.span().as_secs_f32();
    let (frames, out_secs) = sample_frames(&b, secs, fps)?;
    let (w, h) = (b.width, b.height);
    drop(b);
    let detail = write_replay(&folder, &frames, fps, w, h)?;
    Ok(format!(
        "REPLAY captured={captured} span={span:.2}s capture_fps={:.1} reported_fps={reported:.1} target_fps={fps} out_frames={} out_secs={out_secs:.2} -> {detail}",
        captured as f32 / span.max(0.001),
        frames.len()
    ))
}

/// 抓屏/编码耗时基准（判断瓶颈在哪一段）
fn bench_capture(settings: &Settings) -> Result<String, String> {
    let mut grab = Grabber::new()?;
    let mut enc = RgbEncoder::new(
        grab.width,
        grab.height,
        settings.replay_max_height,
        REPLAY_JPEG_QUALITY,
    );
    let n = 40u32;
    let (mut tg, mut te) = (0f64, 0f64);
    let mut bytes = 0usize;
    for _ in 0..n {
        let t = Instant::now();
        grab.capture()?;
        tg += t.elapsed().as_secs_f64();
        let t = Instant::now();
        bytes += enc.encode(grab.buffer())?.len();
        te += t.elapsed().as_secs_f64();
    }
    Ok(format!(
        "BENCH {}x{} -> {}x{} grab={:.1}ms encode={:.1}ms total={:.1}ms max_fps={:.1} jpeg={}KB",
        grab.width,
        grab.height,
        enc.width,
        enc.height,
        tg * 1000.0 / n as f64,
        te * 1000.0 / n as f64,
        (tg + te) * 1000.0 / n as f64,
        n as f64 / (tg + te),
        bytes / n as usize / 1024
    ))
}

fn arg_num(args: &[String], key: &str) -> Option<f64> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
}

/// 找 ffmpeg：先看 PATH，再试常见安装目录（只探测一次）
fn find_ffmpeg() -> Option<PathBuf> {
    static FF: OnceLock<Option<PathBuf>> = OnceLock::new();
    FF.get_or_init(|| {
        let probe = |p: &Path| -> bool {
            Command::new(p)
                .arg("-version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        };
        if probe(Path::new("ffmpeg")) {
            return Some(PathBuf::from("ffmpeg"));
        }
        let mut cands: Vec<PathBuf> = vec![
            PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"),
            PathBuf::from(r"C:\ProgramData\chocolatey\bin\ffmpeg.exe"),
        ];
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            cands.push(PathBuf::from(&la).join("Microsoft/WinGet/Links/ffmpeg.exe"));
            cands.push(PathBuf::from(&la).join("UniGetUI/Chocolatey/bin/ffmpeg.exe"));
        }
        cands.into_iter().find(|c| c.is_file() && probe(c))
    })
    .clone()
}

/// 把 JPEG 帧序列写成 MP4（有 ffmpeg 时）或回退成 JPG 帧目录。
fn write_replay(
    folder: &str,
    frames: &[Arc<Vec<u8>>],
    fps: u32,
    width: u32,
    height: u32,
) -> Result<String, String> {
    if frames.is_empty() {
        return Err("回放缓存为空".into());
    }
    let base = PathBuf::from(folder);
    ensure_dir(&base)?;
    let stamp = timestamp();
    let secs = frames.len() as f32 / fps.max(1) as f32;

    if let Some(ff) = find_ffmpeg() {
        let mp4 = base.join(format!("replay_{stamp}.mp4"));
        match encode_mp4(&ff, &mp4, frames, fps) {
            Ok(()) => {
                return Ok(format!(
                    "{} · {:.1}s / {} 帧 · {}x{}",
                    mp4.to_string_lossy(),
                    secs,
                    frames.len(),
                    width,
                    height
                ))
            }
            Err(e) => crate::log::warn(&format!("ffmpeg 编码失败，回退 JPG 序列: {e}")),
        }
    }

    let dir = base.join(format!("replay_{stamp}_frames"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建回放目录失败: {e}"))?;
    for (i, jpeg) in frames.iter().enumerate() {
        std::fs::write(dir.join(format!("frame_{i:04}.jpg")), jpeg.as_slice())
            .map_err(|e| format!("写入回放帧失败: {e}"))?;
    }
    Ok(format!(
        "{} · {} 张 JPG 帧序列（未找到 ffmpeg，装好后可自动出 MP4）",
        dir.to_string_lossy(),
        frames.len()
    ))
}

/// 通过 stdin 把 MJPEG 流喂给 ffmpeg，避免落地临时帧文件
fn encode_mp4(ff: &Path, mp4: &Path, frames: &[Arc<Vec<u8>>], fps: u32) -> Result<(), String> {
    let mut child = Command::new(ff)
        .args(["-y", "-loglevel", "error"])
        .args(["-f", "image2pipe", "-vcodec", "mjpeg"])
        .args(["-framerate", &fps.max(1).to_string(), "-i", "-"])
        .args(["-c:v", "libx264", "-preset", "veryfast", "-crf", "20"])
        .args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"])
        .arg(mp4)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 ffmpeg 失败: {e}"))?;

    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin 不可用")?;
    // 并发读 stderr，避免管道写满导致死锁
    let drain = child.stderr.take().map(|mut s| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    for f in frames {
        if let Err(e) = stdin.write_all(f) {
            drop(stdin);
            let _ = child.wait();
            let _ = std::fs::remove_file(mp4);
            return Err(format!("写入 ffmpeg 失败: {e}"));
        }
    }
    drop(stdin);
    let status = child.wait().map_err(|e| format!("等待 ffmpeg 失败: {e}"))?;
    let err = drain.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let tail = err.lines().last().unwrap_or("").trim().to_string();
        let _ = std::fs::remove_file(mp4);
        return Err(format!("ffmpeg 退出码 {:?}: {tail}", status.code()));
    }
    if !mp4.is_file() {
        return Err("ffmpeg 未生成输出文件".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_frames_returns_target_count_and_duration() {
        let mut buf = ReplayBuffer::new();
        let base = Instant::now();
        let step = Duration::from_secs_f64(1.0 / 30.0);
        let window = Duration::from_secs(60);
        for i in 0..=180u32 {
            buf.push(base + step * i, vec![i as u8; 4], 64, 64, window);
        }
        let (frames, secs) = sample_frames(&buf, 6.0, 30).expect("ok");
        assert_eq!(frames.len(), 180);
        assert!((secs - 6.0).abs() < 0.001, "secs={secs}");
    }

    #[test]
    fn sample_frames_single_frame_duplicates() {
        let mut buf = ReplayBuffer::new();
        buf.push(
            Instant::now(),
            vec![1, 2, 3, 4],
            8,
            8,
            Duration::from_secs(10),
        );
        let (frames, _) = sample_frames(&buf, 6.0, 30).expect("ok");
        assert_eq!(frames.len(), 2);
    }
}
