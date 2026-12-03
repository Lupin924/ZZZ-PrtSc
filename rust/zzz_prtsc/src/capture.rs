//! 截图 / 剪贴板 / 连拍 / 即时回放，全部在独立工作线程执行，UI 线程零阻塞。
use crate::settings::Settings;
use image::codecs::jpeg::JpegEncoder;
use image::{ImageBuffer, Rgb, RgbImage};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetDC,
    GetMonitorInfoW, MonitorFromWindow, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Ole::CF_DIB;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics;

const CAPTUREBLT: u32 = 0x4000_0000;
const SM_CXSCREEN: i32 = 0;
const SM_CYSCREEN: i32 = 1;
const REPLAY_MEMORY_BUDGET: usize = 96 * 1024 * 1024;

/// 只截取主显示器（不是 Windows PrintScreen 的全部显示器）。
/// 主显示器坐标为负数时也能正确抓取。
fn primary_monitor_rect() -> RECT {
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
    let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    RECT { left: 0, top: 0, right: w, bottom: h }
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
    Done { kind: &'static str, detail: String },
    Progress { current: u32, total: u32 },
    Error(String),
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// 自顶向下的 BGRA 像素
    pub bgra: Vec<u8>,
}

pub fn capture_frame() -> Result<Frame, String> {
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
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        if mem_dc.is_null() || bmp.is_null() {
            if !mem_dc.is_null() { DeleteDC(mem_dc); }
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return Err("创建兼容位图失败".into());
        }
        let old = SelectObject(mem_dc, bmp);
        let ok = BitBlt(mem_dc, 0, 0, w, h, screen_dc, rect.left, rect.top, SRCCOPY | CAPTUREBLT);
        if ok == 0 {
            SelectObject(mem_dc, old);
            DeleteObject(bmp);
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            return Err("BitBlt 抓屏失败".into());
        }

        let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // 负值 = 自顶向下
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let got = GetDIBits(
            mem_dc,
            bmp,
            0,
            h as u32,
            bgra.as_mut_ptr() as *mut _,
            &mut info,
            DIB_RGB_COLORS,
        );

        SelectObject(mem_dc, old);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);

        if got == 0 {
            return Err("GetDIBits 读取像素失败".into());
        }
        Ok(Frame { width: w as u32, height: h as u32, bgra })
    }
}

impl Frame {
    pub fn rgb_image(&self) -> RgbImage {
        let mut rgb = Vec::with_capacity(self.bgra.len() / 4 * 3);
        for px in self.bgra.chunks_exact(4) {
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
        ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(self.width, self.height, rgb)
            .unwrap_or_else(|| ImageBuffer::new(self.width, self.height))
    }

    pub fn jpeg(&self, quality: u8) -> Result<Vec<u8>, String> {
        let img = self.rgb_image();
        let mut out = Cursor::new(Vec::new());
        let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
        enc.encode(img.as_raw(), self.width, self.height, image::ExtendedColorType::Rgb8)
            .map_err(|e| e.to_string())?;
        Ok(out.into_inner())
    }

    pub fn save_png(&self, path: &PathBuf) -> Result<(), String> {
        self.rgb_image().save(path).map_err(|e| e.to_string())
    }
}

pub fn set_clipboard(frame: &Frame) -> Result<(), String> {
    let row = (((frame.width as usize * 4) + 3) / 4) * 4;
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
        dib[dst..dst + frame.width as usize * 4].copy_from_slice(
            &frame.bgra[src..src + frame.width as usize * 4],
        );
    }

    let mut opened = false;
    for _ in 0..20 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return Err("OpenClipboard 超时（剪贴板被其他程序占用）".into());
    }
    unsafe {
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, size);
        if mem.is_null() {
            CloseClipboard();
            return Err("GlobalAlloc 失败".into());
        }
        let ptr = GlobalLock(mem) as *mut u8;
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr, size);
            GlobalUnlock(mem);
        }
        let ok = SetClipboardData(CF_DIB.into(), mem);
        if ok.is_null() {
            CloseClipboard();
            return Err("SetClipboardData 失败".into());
        }
        CloseClipboard();
    }
    Ok(())
}

fn ensure_dir(path: &PathBuf) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("创建截图目录失败: {e}"))
}

fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let rem = secs % 86400;
    format!("{:02}{:02}{:02}", rem / 3600, (rem % 3600) / 60, rem % 60)
}

struct ReplayBuffer {
    frames: Vec<Vec<u8>>,
    bytes: usize,
    width: u32,
    height: u32,
    fps: u32,
}

impl ReplayBuffer {
    fn new() -> Self {
        Self { frames: Vec::new(), bytes: 0, width: 0, height: 0, fps: 30 }
    }
    fn push(&mut self, frame: &Frame, fps: u32, max_frames: usize) {
        if let Ok(jpeg) = frame.jpeg(78) {
            // 环形滚动窗口：超出「时长×帧率」或内存预算时丢最旧的帧
            self.bytes += jpeg.len();
            self.frames.push(jpeg);
            self.width = frame.width;
            self.height = frame.height;
            self.fps = fps;
            while (self.frames.len() > max_frames.max(1) || self.bytes > REPLAY_MEMORY_BUDGET)
                && self.frames.len() > 1
            {
                self.bytes -= self.frames.remove(0).len();
            }
        }
    }
    fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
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
            match self.take_shot(&s.burst_folder, &format!("burst{:02}", i + 1)) {
                Ok(_) => self.emit(CaptureEvent::Progress { current: i + 1, total }),
                Err(e) => self.emit(CaptureEvent::Error(format!("连拍第 {} 帧失败: {e}", i + 1))),
            }
            let elapsed = start.elapsed().as_millis() as u32;
            if elapsed < interval {
                thread::sleep(Duration::from_millis((interval - elapsed) as u64));
            }
            // 连拍期间允许热键再次触发单张截图；StopReplay 仅用于回放
            match self.cmd_rx.try_recv() {
                Ok(CaptureCommand::Screenshot) => {
                    let _ = self.take_shot(&s.screenshot_folder, "shot");
                }
                _ => {}
            }
        }
        self.emit(CaptureEvent::Done { kind: "连拍", detail: format!("{total} 张") });
    }

    /// 进入即时回放：后台线程持续抓屏，滚动保留最近 N 秒画面。
    fn start_replay(&mut self) {
        if self.replay_running.is_some() {
            return;
        }
        let s = self.snap();
        let fps = s.replay_fps.clamp(1, 60);
        let max_frames =
            ((s.replay_seconds.clamp(1.0, 30.0) * fps as f32).ceil() as usize).max(1) + 2;
        if let Ok(mut b) = self.replay.lock() {
            b.clear();
            b.fps = fps;
        }
        let buffer = self.replay.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = thread::spawn(move || {
            let frame_ms = 1000.0 / fps as f32;
            while !stop_thread.load(Ordering::Relaxed) {
                let start = Instant::now();
                if let Ok(frame) = capture_frame() {
                    if let Ok(mut b) = buffer.lock() {
                        b.push(&frame, fps, max_frames);
                    }
                }
                let elapsed = start.elapsed().as_secs_f32() * 1000.0;
                if elapsed < frame_ms {
                    thread::sleep(Duration::from_secs_f32((frame_ms - elapsed) / 1000.0));
                }
            }
        });
        self.replay_running = Some(ReplayRunning { stop, handle });
        self.emit(CaptureEvent::Done {
            kind: "回放录制",
            detail: format!("已缓存最近 {:.0} 秒", s.replay_seconds),
        });
    }

    fn stop_replay(&mut self) {
        if let Some(r) = self.replay_running.take() {
            r.stop.store(true, Ordering::Relaxed);
            let _ = r.handle.join();
        }
    }

    fn save_replay(&self) {
        let (frames, fps) = match self.replay.lock() {
            Ok(b) if !b.frames.is_empty() => (b.frames.clone(), b.fps.max(1)),
            Ok(_) => {
                self.emit(CaptureEvent::Error(
                    "回放缓存为空，请先在「即时回放」模式下录制".into(),
                ));
                return;
            }
            Err(_) => {
                self.emit(CaptureEvent::Error("回放缓冲不可用".into()));
                return;
            }
        };
        let s = self.snap();
        match write_replay(&s.replay_folder, &frames, fps) {
            Ok(detail) => self.emit(CaptureEvent::Done { kind: "即时回放", detail }),
            Err(e) => self.emit(CaptureEvent::Error(e)),
        }
    }

    fn run(&mut self) {
        while let Ok(cmd) = self.cmd_rx.recv() {
            match cmd {
                CaptureCommand::Screenshot => match self.take_shot(&self.snap().screenshot_folder, "shot") {
                    Ok(p) => self.emit(CaptureEvent::Done {
                        kind: "截图",
                        detail: p.to_string_lossy().into_owned(),
                    }),
                    Err(e) => self.emit(CaptureEvent::Error(e)),
                },
                CaptureCommand::Burst => self.do_burst(),
                CaptureCommand::StartReplay => self.start_replay(),
                CaptureCommand::StopReplay => self.stop_replay(),
                CaptureCommand::SaveReplay => self.save_replay(),
            }
        }
        self.stop_replay();
    }
}

pub fn spawn(settings: Arc<RwLock<Settings>>) -> (Sender<CaptureCommand>, Receiver<CaptureEvent>, JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let mut worker = CaptureWorker {
        cmd_rx,
        event_tx,
        settings,
        replay: Arc::new(Mutex::new(ReplayBuffer::new())),
        replay_running: None,
    };
    let handle = thread::spawn(move || worker.run());
    (cmd_tx, event_rx, handle)
}

/// 轻量命令行模式：带截图类参数时不打开 GUI，直接执行并退出，便于脚本调用与自动化自检。
/// 返回 true 表示已作为 CLI 处理完毕。
pub fn try_run_cli() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |f: &str| args.iter().any(|a| a == f);
    let shot = has("--shot");
    let burst = has("--burst");
    let replay = has("--replay");
    if !(shot || burst || replay) {
        return false;
    }
    let settings = Settings::load();
    let folder = settings.screenshot_folder.clone();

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
        let burst_dir = settings.burst_folder.clone();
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
    if replay {
        let secs = arg_num(&args, "--secs").unwrap_or(settings.replay_seconds as f64) as f32;
        let fps = settings.replay_fps.clamp(1, 60);
        let frame_ms = 1000.0 / fps as f32;
        let deadline = Instant::now() + Duration::from_secs_f32(secs.clamp(1.0, 30.0));
        let mut frames: Vec<Vec<u8>> = Vec::new();
        while Instant::now() < deadline {
            let start = Instant::now();
            if let Ok(f) = capture_frame() {
                if let Ok(j) = f.jpeg(78) {
                    frames.push(j);
                }
            }
            let el = start.elapsed().as_secs_f32() * 1000.0;
            if el < frame_ms {
                thread::sleep(Duration::from_secs_f32((frame_ms - el) / 1000.0));
            }
        }
        match write_replay(&settings.replay_folder, &frames, fps) {
            Ok(d) => println!("REPLAY {} frames -> {}", frames.len(), d),
            Err(e) => eprintln!("ERR {e}"),
        }
    }
    true
}

fn arg_num(args: &[String], key: &str) -> Option<f64> {
    args.iter()
        .position(|a| a == key)
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
}

/// 把 JPEG 帧序列写成 MP4（有 ffmpeg 时）或回退为 JPG 帧目录。
fn write_replay(folder: &str, frames: &[Vec<u8>], fps: u32) -> Result<String, String> {
    if frames.is_empty() {
        return Err("回放缓存为空".into());
    }
    let base = PathBuf::from(folder);
    ensure_dir(&base)?;
    let dir = base.join(format!("replay_{}", timestamp()));
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建回放目录失败: {e}"))?;
    for (i, jpeg) in frames.iter().enumerate() {
        std::fs::write(dir.join(format!("frame_{:04}.jpg", i)), jpeg)
            .map_err(|_| "写入回放帧失败".to_string())?;
    }
    let mp4 = dir.join("replay.mp4");
    let ok = std::process::Command::new("ffmpeg")
        .arg("-y")
        .arg("-loglevel").arg("error")
        .arg("-framerate").arg(fps.to_string())
        .arg("-i").arg(dir.join("frame_%04d.jpg"))
        .arg("-c:v").arg("libx264")
        .arg("-pix_fmt").arg("yuv420p")
        .arg(&mp4)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        Ok(mp4.to_string_lossy().into_owned())
    } else {
        Ok(format!("{} (无 ffmpeg，已存 JPG 帧序列)", dir.to_string_lossy()))
    }
}
