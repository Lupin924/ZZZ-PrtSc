//! 硬件编码回放缓存（OBS 思路：GPU 抓屏 + 硬件编码 → 分段环形缓冲 → 热键落盘）。
//!
//! 为什么要这个模块：原来的「CPU 抓屏 + CPU JPEG 编码」在 1080p/30 就要吃掉 45%~52% CPU，
//! 而且抓屏和编码都在跟游戏抢 CPU。换到 GPU 侧之后：
//!   * 抓屏走 Desktop Duplication（`ddagrab`），画面全程留在显存，不落 CPU；
//!   * 编码走 NVENC / QSV / AMF 这些显卡上的独立编码单元，几乎不占 GPU 的 3D 性能；
//!   * 我们只在内存里记录「已编码的分片」，热键时把最后 N 片拼成 mp4。
//!
//! 兼容性策略：不猜机器配置，启动时**真的跑一遍**候选管线（各 2 秒），
//! 取第一个能稳定出片的；全都不行就返回 None，调用方回落到原来的 JPEG 方案。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 进程级作业对象：把每个 ffmpeg 子进程挂进来，并设置 KILL_ON_JOB_CLOSE。
/// 这样主进程无论以何种方式退出（正常退出、panic=abort、任务管理器强杀），
/// Windows 都会在作业句柄关闭时连带杀掉所有 ffmpeg，彻底避免孤儿进程占满 CPU。
#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    static JOB: OnceLock<isize> = OnceLock::new();

    fn handle() -> isize {
        *JOB.get_or_init(|| {
            // SAFETY: 仅创建作业对象并设置限额标志；失败返回 0，后续 adopt 直接跳过。
            unsafe {
                let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if h.is_null() {
                    return 0;
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                h as isize
            }
        })
    }

    /// 把子进程挂到作业对象。失败（例如本进程已在禁止 breakaway 的作业里）则静默忽略，
    /// 仍由 Drop / taskkill 兜底。
    pub fn adopt(child: &Child) {
        let j = handle();
        if j == 0 {
            return;
        }
        // SAFETY: j 是本进程长期持有的有效作业句柄，child 刚 spawn 出来仍存活。
        unsafe {
            let _ = AssignProcessToJobObject(j as HANDLE, child.as_raw_handle() as HANDLE);
        }
    }
}

/// 一条可用的管线：用哪个 ffmpeg、怎么抓屏、怎么编码。
#[derive(Clone, Debug)]
pub struct Cap {
    pub ffmpeg: PathBuf,
    /// 输出端（编码器 + 质量参数 + 分片参数）之前的全部参数
    pub head: Vec<String>,
    /// 展示给用户的名字，如 "NVENC（显卡编码）"
    pub label: String,
    /// 编码器 id，如 h264_nvenc
    pub encoder: String,
    /// 抓屏方式，ddagrab / gdigrab
    pub capture: String,
}

impl Cap {
    /// 编码分片到 dir 的完整命令行。
    /// `limit` 给 Some 时在输入前加 `-t`，让 ffmpeg 自己到点退出（探测用，避免残留进程）
    /// `scale` 给 Some(高度) 时缩放到该高度（回放画质设置）
    fn segment_args(
        &self,
        dir: &Path,
        bitrate: &str,
        gop: u32,
        limit: Option<f32>,
        scale: Option<u32>,
    ) -> Vec<String> {
        let mut a: Vec<String> = Vec::new();
        let mut head = self.head.clone();
        if let Some(secs) = limit {
            // 插在最后一个 -i 之前 = 限制输入时长
            if let Some(pos) = head.iter().rposition(|x| x == "-i") {
                head.insert(pos, "-t".to_string());
                head.insert(pos + 1, format!("{secs}"));
            }
        }
        if let Some(h) = scale {
            let s = format!("scale=-2:{h}");
            if let Some(pos) = head.iter().position(|x| x == "-vf") {
                // 已有 hwdownload,format=bgra，追加缩放即可
                let merged = format!("{},{}", head[pos + 1], s);
                head[pos + 1] = merged;
            } else if self.capture == "gdigrab" {
                head.push("-vf".into());
                head.push(s);
            }
            // ddagrab + NVENC 是零拷贝 d3d11 帧，filter 里缩不了；GPU 编码几乎不占 CPU，保持原画质
        }
        a.extend(head);
        a.push("-c:v".into());
        a.push(self.encoder.clone());
        match self.encoder.as_str() {
            "h264_nvenc" => {
                for s in ["-preset", "p5", "-tune", "hq", "-rc", "vbr"] {
                    a.push(s.into());
                }
                a.push("-b:v".into());
                a.push(bitrate.into());
            }
            "h264_qsv" => {
                for s in ["-preset", "fast"] {
                    a.push(s.into());
                }
                a.push("-b:v".into());
                a.push(bitrate.into());
            }
            "h264_amf" => {
                for s in ["-quality", "speed"] {
                    a.push(s.into());
                }
                a.push("-b:v".into());
                a.push(bitrate.into());
            }
            _ => {
                for s in ["-preset", "ultrafast", "-crf", "23", "-threads", "2"] {
                    a.push(s.into());
                }
            }
        }
        // 必须统一成 yuv420p：ddagrab 出来的是 bgra，libx264 会自作主张编成
        // High 4:4:4 Predictive，Windows 自带播放器/电视机解码不了（报“出现问题”）
        a.push("-pix_fmt".into());
        a.push("yuv420p".into());
        a.push("-g".into());
        a.push(gop.to_string());
        a.push("-sc_threshold".into());
        a.push("0".into());
        a.push("-f".into());
        a.push("segment".into());
        a.push("-segment_time".into());
        a.push("1".into());
        a.push("-reset_timestamps".into());
        a.push("1".into());
        a.push("-segment_format".into());
        a.push("mpegts".into());
        a.push("-progress".into());
        a.push("pipe:1".into());
        a.push("-nostats".into());
        a.push(dir.join("seg_%05d.ts").to_string_lossy().into_owned());
        a
    }
}

fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// 强杀子进程：先 kill，等 1.5 秒还活着就 taskkill /F 兜底
/// （某些 hw 抓屏管线会卡在 D3D 里不响应 TerminateProcess 之后的收尾）
fn hard_kill(child: &mut Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            let _ = child.wait();
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let pid = child.id().to_string();
    let mut cmd = Command::new("taskkill");
    cmd.args(["/F", "/T", "/PID", &pid]);
    no_window(&mut cmd);
    let _ = cmd.status();
    let _ = child.wait();
}

/// 找 ffmpeg：程序目录 → 程序目录/bin → PATH → 常见安装位置
pub fn ffmpeg_path() -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("ffmpeg.exe"));
            cands.push(dir.join("bin").join("ffmpeg.exe"));
            if let Some(up) = dir.parent() {
                cands.push(up.join("ffmpeg.exe"));
            }
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for p in path.split(';') {
            if !p.trim().is_empty() {
                cands.push(PathBuf::from(p).join("ffmpeg.exe"));
            }
        }
    }
    for p in [
        r"C:\ffmpeg\bin\ffmpeg.exe",
        r"C:\Program Files\ffmpeg\bin\ffmpeg.exe",
        r"C:\Users\Public\ffmpeg\bin\ffmpeg.exe",
    ] {
        cands.push(PathBuf::from(p));
    }
    // Chocolatey/scoop 的 ffmpeg.exe 常常是个 10~400KB 的 shim，它会再拉起真正的 ffmpeg，
    // 结果进程数翻倍、kill 也杀不干净。优先挑体积正常的真身。
    let real = |p: &PathBuf| {
        p.is_file()
            && std::fs::metadata(p)
                .map(|m| m.len() > 1_000_000)
                .unwrap_or(false)
    };
    if let Some(p) = cands.iter().find(|p| real(p)) {
        return Some(p.clone());
    }
    // 只找到 shim：顺着 shim 目录往上找包管理器装的真身
    // （Chocolatey: <root>\bin\ffmpeg.exe → <root>\lib\ffmpeg\tools\ffmpeg\bin\ffmpeg.exe）
    for shim in cands.iter().filter(|p| p.is_file()) {
        let mut dir = shim.parent().map(|d| d.to_path_buf());
        for _ in 0..3 {
            let Some(d) = dir else { break };
            for pkg in ["lib", "apps"] {
                let base = d.join(pkg);
                if let Ok(rd) = std::fs::read_dir(&base) {
                    for e in rd.flatten() {
                        if !e.file_name().to_string_lossy().starts_with("ffmpeg") {
                            continue;
                        }
                        for sub in ["tools/ffmpeg/bin/ffmpeg.exe", "current/bin/ffmpeg.exe"] {
                            let cand = e.path().join(sub);
                            if real(&cand) {
                                return Some(cand);
                            }
                        }
                    }
                }
            }
            dir = d.parent().map(|x| x.to_path_buf());
        }
    }
    cands.into_iter().find(|p| p.is_file())
}

#[derive(Clone)]
struct Candidate {
    capture: &'static str,
    encoder: &'static str,
    head: Vec<String>,
}

fn candidates(ff: &Path, fps: u32, monitor: u32) -> Vec<Candidate> {
    let fr = fps.to_string();
    let idx = monitor.to_string();
    let ddagrab_in = |dev: &str| -> Vec<String> {
        vec![
            "-init_hw_device".into(),
            format!("d3d11va={dev}"),
            "-filter_hw_device".into(),
            dev.into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("ddagrab=output_idx={idx}:framerate={fr}"),
        ]
    };
    let gdigrab_in = vec![
        "-f".to_string(),
        "gdigrab".to_string(),
        "-framerate".to_string(),
        fr.clone(),
        "-i".to_string(),
        "desktop".to_string(),
    ];
    let hwdl = vec!["-vf".to_string(), "hwdownload,format=bgra".to_string()];
    let mut out = Vec::new();
    let _ = ff;
    // 1. 独显 NVIDIA：DDA 零拷贝直入 NVENC（4060 这类机器走这条，CPU/GPU 都几乎无感）
    out.push(Candidate {
        capture: "ddagrab",
        encoder: "h264_nvenc",
        head: ddagrab_in("d3d"),
    });
    // 2. Intel 核显 / AMD 核显：DDA 取帧后交硬件编码器
    let mut q = ddagrab_in("d3d");
    q.extend(hwdl.clone());
    out.push(Candidate {
        capture: "ddagrab",
        encoder: "h264_qsv",
        head: q,
    });
    let mut am = ddagrab_in("d3d");
    am.extend(hwdl.clone());
    out.push(Candidate {
        capture: "ddagrab",
        encoder: "h264_amf",
        head: am,
    });
    // 3. DDA 可用但没有硬件编码器：DDA + libx264（抓屏仍不占 CPU 拷贝）
    let mut x = ddagrab_in("d3d");
    x.extend(hwdl);
    out.push(Candidate {
        capture: "ddagrab",
        encoder: "libx264",
        head: x,
    });
    // 4. DDA 被占用/不可用（远程桌面、多显卡切换）：退回 GDI 抓屏
    for enc in ["h264_nvenc", "h264_qsv", "h264_amf", "libx264"] {
        out.push(Candidate {
            capture: "gdigrab",
            encoder: enc,
            head: gdigrab_in.clone(),
        });
    }
    out
}

fn try_candidate(ff: &Path, c: &Candidate, dir: &Path, fps: u32) -> Option<f64> {
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::create_dir_all(dir);
    let cap = Cap {
        ffmpeg: ff.to_path_buf(),
        head: c.head.clone(),
        label: String::new(),
        encoder: c.encoder.to_string(),
        capture: c.capture.to_string(),
    };
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".into(),
        "error".into(),
    ];
    args.extend(cap.segment_args(dir, "8M", fps, Some(3.0), None));
    let mut cmd = Command::new(ff);
    cmd.args(&args);
    no_window(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    #[cfg(windows)]
    job::adopt(&child);
    // 读 -progress 的 frame= 行，最多看 3 秒；用「实际编出多少帧 / 墙钟秒数」算吞吐。
    // 注意不能用 fps= —— 那是媒体帧率（帧数/媒体时间），编码跟不上时它照样显示 30。
    let mut frames = 0u64;
    let t0 = Instant::now();
    // 用独立线程读 -progress，主线程带超时等待：ffmpeg 初始化卡住时也不会把 detect 挂死
    let (txp, rxp) = std::sync::mpsc::channel::<u64>();
    if let Some(out) = child.stdout.take() {
        thread::spawn(move || {
            let rd = BufReader::new(out);
            for line in rd.lines() {
                let Ok(line) = line else { break };
                if let Some(v) = line.strip_prefix("frame=") {
                    if let Ok(n) = v.trim().parse::<u64>() {
                        if txp.send(n).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    let deadline = t0 + Duration::from_secs(4);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rxp.recv_timeout(left) {
            Ok(n) => frames = n,
            Err(_) => break,
        }
    }
    let wall = t0.elapsed().as_secs_f64().max(0.5);
    hard_kill(&mut child);
    let mut n = 0;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().map(|x| x == "ts").unwrap_or(false) {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    // 至少出 1 片、总大小 150KB 以上，才算这条路真的能跑
    if n >= 1 && bytes > 150_000 {
        Some(frames as f64 / wall)
    } else {
        None
    }
}

fn cache_path() -> PathBuf {
    crate::log::data_dir().join("encoder.txt")
}

/// 缓存的管线失效（启动失败 / 中途挂了）时清掉，下次启动重新探测
pub fn clear_cache() {
    let _ = std::fs::remove_file(cache_path());
}

/// 是否已经有探测结果（首次探测要十几秒，UI 可以先提示一下）
pub fn has_cache() -> bool {
    cache_path().is_file()
}

/// 清掉缓存分片目录（上次被强杀时来不及自己收拾，避免长期占盘）
pub fn cleanup_cache_dir() {
    let tmp = std::env::temp_dir();
    if let Ok(rd) = std::fs::read_dir(&tmp) {
        for e in rd.flatten() {
            let name = e.file_name();
            let n = name.to_string_lossy();
            if n.starts_with("zzz_prtsc_cache") || n.starts_with("zzz_prtsc_probe") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

fn label_of(encoder: &str, capture: &str) -> String {
    let enc = match encoder {
        "h264_nvenc" => "NVENC 硬件编码",
        "h264_qsv" => "QSV 硬件编码",
        "h264_amf" => "AMF 硬件编码",
        _ => "x264 软件编码",
    };
    let cap = if capture == "ddagrab" {
        "GPU 抓屏"
    } else {
        "GDI 抓屏"
    };
    format!("{enc} · {cap}")
}

/// 探测一次并缓存结果（缓存写在 data_dir/encoder.txt）
/// 探测失败的机器也缓存成 `none|<时间戳>`，7 天内不再重复探测（探测一次要 20 多秒）
pub fn detect(fps: u32) -> Option<Cap> {
    let ff = ffmpeg_path()?;
    // 缓存命中：只认上次成功的那条，且 ffmpeg 还在
    if let Ok(txt) = std::fs::read_to_string(cache_path()) {
        let t = txt.trim();
        if let Some((cap_name, enc)) = t.split_once('|') {
            if cap_name == "none" {
                // 失败缓存：7 天后允许重试（换显卡 / 装驱动）
                let stamp = enc.parse::<u64>().unwrap_or(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                if now.saturating_sub(stamp) < 7 * 24 * 3600 {
                    crate::log::info("上次探测无可用编码管线，走兼容模式");
                    return None;
                }
            } else {
                for c in candidates(&ff, fps, 0) {
                    if c.capture == cap_name && c.encoder == enc {
                        return Some(Cap {
                            ffmpeg: ff.clone(),
                            head: c.head,
                            label: label_of(enc, cap_name),
                            encoder: enc.to_string(),
                            capture: cap_name.to_string(),
                        });
                    }
                }
            }
        }
    }
    let dir = std::env::temp_dir().join("zzz_prtsc_probe");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    // 边探测边打分：优先选能跑满目标帧率的，硬件编码排前面；都跑不满就选实测最快的。
    // 门槛：实测帧率至少要到目标的 60%（否则录出来就是慢动作，不如回落 JPEG）
    let good = (fps as f64) * 0.75;
    let floor = ((fps as f64) * 0.6).max(6.0);
    let mut best: Option<(f64, Candidate)> = None;
    for c in candidates(&ff, fps, 0) {
        let Some(f) = try_candidate(&ff, &c, &dir, fps) else {
            continue;
        };
        if f < floor {
            crate::log::info(&format!(
                "{} / {} 只有 {f:.1} fps，跳过",
                c.capture, c.encoder
            ));
            continue;
        }
        let better = match &best {
            None => true,
            Some((bf, _)) => f > *bf,
        };
        if better {
            best = Some((f, c.clone()));
        }
        if f >= good {
            best = Some((f, c));
            break;
        }
    }
    if let Some((f, c)) = best {
        let _ = std::fs::create_dir_all(crate::log::data_dir());
        let _ = std::fs::write(cache_path(), format!("{}|{}", c.capture, c.encoder));
        crate::log::info(&format!(
            "回放编码管线: {} / {} （实测 {:.1} fps，目标 {fps}）",
            c.capture, c.encoder, f
        ));
        return Some(Cap {
            ffmpeg: ff.clone(),
            head: c.head.clone(),
            label: label_of(c.encoder, c.capture),
            encoder: c.encoder.to_string(),
            capture: c.capture.to_string(),
        });
    }
    crate::log::warn("没有可用的硬件编码管线，回落到 JPEG 方案");
    let _ = std::fs::create_dir_all(crate::log::data_dir());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = std::fs::write(cache_path(), format!("none|{now}"));
    None
}

/// 分段环形缓冲：ffmpeg 持续写 1 秒一片的 ts，我们只保留最近 N+2 片。
pub struct Recorder {
    child: Child,
    ffmpeg: PathBuf,
    dir: PathBuf,
    keep: usize,
    started: Instant,
    pub label: String,
    pub fps_x10: Arc<AtomicU32>,
    /// 已编码的媒体时间（微秒），由 ffmpeg -progress 上报
    out_us: Arc<AtomicU64>,
    stop_flag: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Recorder {
    pub fn start(cap: &Cap, seconds: f32, fps: u32, max_height: u32) -> Result<Recorder, String> {
        let secs = seconds.clamp(1.0, 30.0).round().max(1.0) as usize;
        let keep = secs + 2;
        let dir = std::env::temp_dir().join(format!("zzz_prtsc_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("缓存目录不可用: {e}"))?;
        // 按输出分辨率给码率：720p 不需要 8M，1080p/60 才吃满
        let bitrate = if max_height == 0 {
            if fps >= 60 {
                "12M"
            } else {
                "8M"
            }
        } else if max_height <= 720 {
            if fps >= 60 {
                "8M"
            } else {
                "5M"
            }
        } else if fps >= 60 {
            "12M"
        } else {
            "8M"
        };
        let scale = if max_height == 0 {
            None
        } else {
            Some(max_height)
        };
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".into(),
            "error".into(),
        ];
        args.extend(cap.segment_args(&dir, bitrate, fps.max(1), None, scale));
        let mut cmd = Command::new(&cap.ffmpeg);
        cmd.args(&args);
        no_window(&mut cmd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("启动编码器失败: {e}"))?;
        #[cfg(windows)]
        job::adopt(&child);
        crate::log::info(&format!(
            "回放编码器启动 pid={} dir={}",
            child.id(),
            dir.to_string_lossy()
        ));

        let fps_x10 = Arc::new(AtomicU32::new(0));
        let out_us = Arc::new(AtomicU64::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let reader = child.stdout.take().map(|out| {
            let fx = fps_x10.clone();
            let ou = out_us.clone();
            let st = stop_flag.clone();
            thread::spawn(move || {
                let rd = BufReader::new(out);
                for line in rd.lines() {
                    if st.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(line) = line else { break };
                    if let Some(v) = line.strip_prefix("fps=") {
                        if let Ok(f) = v.trim().parse::<f64>() {
                            fx.store((f * 10.0) as u32, Ordering::Relaxed);
                        }
                    } else if let Some(v) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = v.trim().parse::<u64>() {
                            ou.store(us, Ordering::Relaxed);
                        }
                    }
                }
            })
        });
        Ok(Recorder {
            child,
            ffmpeg: cap.ffmpeg.clone(),
            dir,
            keep,
            started: Instant::now(),
            label: cap.label.clone(),
            fps_x10,
            out_us,
            stop_flag,
            reader,
        })
    }

    /// 已经缓冲了多久（不会超过目标时长）—— 以 ffmpeg 实际编码进去的媒体时间为准，
    /// 编码跟不上时不会虚报「已经缓存满了」
    pub fn buffered(&self, seconds: f32) -> Duration {
        let want = Duration::from_secs_f32(seconds);
        let media = Duration::from_micros(self.out_us.load(Ordering::Relaxed));
        let wall = self.started.elapsed();
        if media.is_zero() {
            // 还没收到 progress：短时间用墙钟，超过 3 秒仍无进度就当作 0
            if wall < Duration::from_secs(3) {
                wall.min(want)
            } else {
                Duration::ZERO
            }
        } else {
            media.min(want)
        }
    }

    pub fn fps(&self) -> f32 {
        self.fps_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    fn segments(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "ts").unwrap_or(false))
                .collect(),
            Err(_) => Vec::new(),
        };
        v.sort();
        v
    }

    /// 轮询：清掉过期分片（环形缓冲），顺便看编码器还活着没 / 跟不跟得上
    pub fn tick(&mut self) -> bool {
        let segs = self.segments();
        if segs.len() > self.keep {
            for p in &segs[..segs.len() - self.keep] {
                let _ = std::fs::remove_file(p);
            }
        }
        if !matches!(self.child.try_wait(), Ok(None)) {
            return false;
        }
        // 编码跟不上（媒体时间明显落后墙钟）→ 直接判失败，让上层回落到 JPEG 方案，
        // 否则录出来会是慢动作，缓冲时长也是假的
        // 注意留出启动余量：ddagrab 建会话 + 第一片闭合前 out_time 是 0，别误判成跟不上
        let wall = self.started.elapsed().as_secs_f64();
        let media = self.out_us.load(Ordering::Relaxed) as f64 / 1_000_000.0;
        let steady = wall - 4.0;
        if steady > 6.0 && media < steady * 0.5 {
            crate::log::warn(&format!(
                "编码跟不上: 墙钟 {wall:.1}s 只编码了 {media:.1}s，回落兼容模式"
            ));
            return false;
        }
        true
    }

    /// 保存最近 N 秒：把最后 N 片 ts 无损拼成 mp4
    pub fn save(&mut self, seconds: f32, dest: &Path) -> Result<String, String> {
        let mut segs = self.segments();
        let want = seconds.clamp(1.0, 30.0).round().max(1.0) as usize;
        // 最新一片还在写，尾部不完整：拼进去会让播放器在结尾报解码错误（花屏/绿块），
        // 所以保存时丢掉正在写的那一片
        // 需要至少 2 片：最新一片还在写，丢掉它后仍要有内容可拼，否则单半片会花屏
        if segs.len() < 2 {
            return Err("缓存还没攒够，再等 1~2 秒".into());
        }
        segs.pop();
        if segs.is_empty() {
            return Err("缓存还没攒够，再等 1~2 秒".into());
        }
        // 多取一片再用 -t 截到正好 want 秒（分片边界和秒数不完全对齐，少取会短一秒）
        let take = (want + 1).min(segs.len());
        let chosen = &segs[segs.len() - take..];
        let list = self.dir.join("list.txt");
        let mut body = String::new();
        for p in chosen {
            body.push_str(&format!(
                "file '{}'\n",
                p.to_string_lossy().replace('\\', "/")
            ));
        }
        std::fs::write(&list, body).map_err(|e| format!("写拼接清单失败: {e}"))?;
        let name = format!("replay_{}.mp4", crate::capture::timestamp());
        std::fs::create_dir_all(dest).map_err(|e| format!("保存目录不可用: {e}"))?;
        let out = dest.join(&name);
        let mut cmd = Command::new(&self.ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            &list.to_string_lossy(),
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "-avoid_negative_ts",
            "make_zero",
            "-t",
            &format!("{want}"),
            &out.to_string_lossy(),
        ]);
        no_window(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("拼接失败: {e}"))?;
        #[cfg(windows)]
        job::adopt(&child);
        // 拼接也可能卡死（坏分片/磁盘满）：最多等 30 秒，超时硬杀，避免永久占用 shared 锁
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut timed_out = false;
        let mut ok = false;
        loop {
            match child.try_wait() {
                Ok(Some(s)) => {
                    ok = s.success();
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        hard_kill(&mut child);
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        let mut errbuf = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut se, &mut errbuf);
        }
        let _ = std::fs::remove_file(&list);
        if !ok {
            let _ = std::fs::remove_file(&out); // 失败/超时：不留半截 mp4
            if timed_out {
                return Err("拼接超时（30 秒），已放弃".into());
            }
            let last = errbuf
                .trim()
                .lines()
                .last()
                .unwrap_or("未知错误")
                .to_string();
            return Err(format!("拼接失败: {last}"));
        }
        Ok(out.to_string_lossy().into_owned())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        crate::log::info(&format!("回放编码器关闭 pid={}", self.child.id()));
        self.stop_flag.store(true, Ordering::Relaxed);
        // 让 ffmpeg 干净收尾（q），再兜底 kill
        if let Some(mut si) = self.child.stdin.take() {
            let _ = si.write_all(b"q\n");
            let _ = si.flush();
        }
        thread::sleep(Duration::from_millis(120));
        hard_kill(&mut self.child);
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 回放线程与保存命令之间的共享句柄
pub type SharedRecorder = Arc<Mutex<Option<Recorder>>>;

pub fn shared() -> SharedRecorder {
    Arc::new(Mutex::new(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(head: Vec<&str>, capture: &str) -> Cap {
        Cap {
            ffmpeg: PathBuf::from("ffmpeg"),
            head: head.into_iter().map(|s| s.to_string()).collect(),
            label: String::new(),
            encoder: "h264_nvenc".into(),
            capture: capture.into(),
        }
    }

    #[test]
    fn segment_args_adds_pix_fmt_and_segments() {
        let a = cap(vec!["-f", "lavfi", "-i", "testsrc"], "ddagrab").segment_args(
            Path::new("C:/tmp"),
            "5M",
            30,
            None,
            None,
        );
        assert!(a
            .windows(2)
            .any(|w| w[0] == "-pix_fmt" && w[1] == "yuv420p"));
        assert!(a.windows(2).any(|w| w[0] == "-segment_time"));
        assert!(!a.iter().any(|x| x == "-t"));
    }

    #[test]
    fn segment_args_limit_inserts_t_before_last_i() {
        let a = cap(vec!["-f", "lavfi", "-i", "testsrc"], "ddagrab").segment_args(
            Path::new("C:/tmp"),
            "5M",
            30,
            Some(3.0),
            None,
        );
        let pos_t = a.iter().position(|x| x == "-t").expect("有 -t");
        let pos_i = a.iter().rposition(|x| x == "-i").expect("有 -i");
        assert!(pos_t < pos_i);
    }

    #[test]
    fn segment_args_scale_for_gdigrab() {
        let a = cap(vec!["-f", "gdigrab", "-i", "desktop"], "gdigrab").segment_args(
            Path::new("C:/tmp"),
            "5M",
            30,
            None,
            Some(720),
        );
        assert!(a.iter().any(|x| x == "scale=-2:720"));
    }

    #[test]
    fn segment_args_scale_merges_existing_vf() {
        let a = cap(
            vec!["-vf", "hwdownload,format=bgra", "-f", "lavfi", "-i", "x"],
            "ddagrab",
        )
        .segment_args(Path::new("C:/tmp"), "5M", 30, None, Some(1080));
        assert!(a
            .iter()
            .any(|x| x == "hwdownload,format=bgra,scale=-2:1080"));
    }
}
