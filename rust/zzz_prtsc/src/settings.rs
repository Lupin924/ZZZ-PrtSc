//! 精简配置：对齐原 Python 版 v1.1.3 的六项用户设置
//! （连拍时长/频率/目录、回放时长/帧率/目录），其余内部参数全部固定。
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 总开关（内部保留）
    pub enabled: bool,
    /// 单张截图保存目录（内部保留，不在设置面板暴露）
    pub screenshot_folder: String,
    /// 连拍时长（秒）
    pub burst_duration: f32,
    /// 连拍频率（张/秒）
    pub burst_fps: u32,
    /// 连拍保存目录
    pub burst_folder: String,
    /// 回放时长（秒）
    pub replay_seconds: f32,
    /// 回放帧率
    pub replay_fps: u32,
    /// 回放保存目录
    pub replay_folder: String,
    /// 关闭窗口时最小化到托盘（内部固定 true）
    pub minimize_to_tray: bool,
    /// 截图热键（键盘，固定可选，默认 PrintScreen = 0x2C）
    pub hotkey_vk: u32,
    pub hotkey_enabled: bool,
    /// 手柄触发按键（XInput 按钮掩码，默认 Back/View = 0x0020）
    pub gamepad_button: u32,
    /// 手柄控制（自动检测，内部固定 true）
    pub gamepad_enabled: bool,
    /// 旧版残留字段，保留以兼容历史 settings.json
    pub widget_enabled: bool,
    pub widget_opacity: f32,
}

impl Default for Settings {
    fn default() -> Self {
        let base = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("screenshots");
        let burst = base.join("Burst");
        let replay = base.join("Replay");
        Self {
            enabled: true,
            screenshot_folder: base.to_string_lossy().into_owned(),
            burst_duration: 3.0,
            burst_fps: 3,
            burst_folder: burst.to_string_lossy().into_owned(),
            replay_seconds: 6.0,
            replay_fps: 30,
            replay_folder: replay.to_string_lossy().into_owned(),
            minimize_to_tray: true,
            hotkey_vk: 0x2C,
            hotkey_enabled: true,
            gamepad_button: 0x0020,
            gamepad_enabled: true,
            widget_enabled: false,
            widget_opacity: 0.85,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let text = text.trim_start_matches('\u{feff}');
                match serde_json::from_str::<Self>(text) {
                    Ok(mut s) => {
                        let d = Self::default();
                        if !s.burst_duration.is_finite() || s.burst_duration < 3.0 {
                            s.burst_duration = d.burst_duration;
                        }
                        s.burst_duration = s.burst_duration.clamp(3.0, 10.0).round();
                        if s.burst_fps == 0 {
                            s.burst_fps = d.burst_fps;
                        }
                        s.burst_fps = s.burst_fps.clamp(3, 10);
                        if !s.replay_seconds.is_finite() || s.replay_seconds < 3.0 {
                            s.replay_seconds = d.replay_seconds;
                        }
                        // 回放时长 3~15 秒，3 秒一档
                        s.replay_seconds = ((s.replay_seconds.clamp(3.0, 15.0) / 3.0).round() * 3.0).clamp(3.0, 15.0);
                        // 回放帧率固定 24/30/60 三档
                        s.replay_fps = match s.replay_fps {
                            v if v <= 27 => 24,
                            v if v <= 45 => 30,
                            _ => 60,
                        };
                        if s.hotkey_vk == 0 {
                            s.hotkey_vk = d.hotkey_vk;
                        }
                        if s.burst_folder.is_empty() {
                            s.burst_folder = d.burst_folder;
                        }
                        if s.replay_folder.is_empty() {
                            s.replay_folder = d.replay_folder;
                        }
                        if s.screenshot_folder.is_empty() {
                            s.screenshot_folder = d.screenshot_folder;
                        }
                        s
                    }
                    Err(e) => {
                        crate::log::warn(&format!("settings.json 解析失败，使用默认配置: {e}"));
                        Self::default()
                    }
                }
            }
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let path = Self::path();
        match serde_json::to_string_pretty(self) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    crate::log::warn(&format!("保存配置失败: {e}"));
                }
            }
            Err(e) => crate::log::warn(&format!("序列化配置失败: {e}")),
        }
    }
}
