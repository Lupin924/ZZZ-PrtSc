//! 精简配置：对齐原 Python 版 v1.1.3 的六项用户设置
//! （连拍时长/频率/目录、回放时长/帧率/目录），其余内部参数全部固定。
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 总开关（内部保留）
    pub enabled: bool,
    /// 保存根目录（唯一可配置目录）。三种模式自动在其中建子目录：
    ///   普通截图 → 根目录本身
    ///   连拍     → 根目录\Burst
    ///   回放     → 根目录\Replay
    pub save_root: String,
    /// 连拍时长（秒）
    pub burst_duration: f32,
    /// 连拍频率（张/秒）
    pub burst_fps: u32,
    /// 回放时长（秒）
    pub replay_seconds: f32,
    /// 回放帧率
    pub replay_fps: u32,
    /// 回放缓存画质：缓存帧的最大高度（0 = 原画，否则 540 / 720 / 1080）。
    /// 抓屏+编码是回放的瓶颈，降低此值能显著提升实际可缓存帧率。
    pub replay_max_height: u32,
    /// 关闭窗口时最小化到托盘（内部固定 true）
    pub minimize_to_tray: bool,
    /// 截图热键（键盘，固定可选，默认 PrintScreen = 0x2C）
    pub hotkey_vk: u32,
    pub hotkey_enabled: bool,
    /// 手柄触发按键编码（沿用旧版 XInput 掩码，默认 Create/View = 0x0020）
    pub gamepad_button: u32,
    /// 手柄控制（自动检测，内部固定 true）
    pub gamepad_enabled: bool,
    /// 旧版残留字段，保留以兼容历史 settings.json
    pub widget_enabled: bool,
    pub widget_opacity: f32,

    // ---- 界面状态记忆（退出时保存，启动时恢复）----
    /// 上次窗口左上角 X（未保存过为 NULL 表示用默认位置）
    pub window_x: Option<i32>,
    /// 上次窗口左上角 Y
    pub window_y: Option<i32>,
    /// 上次所在模式：0=普通截图 1=连拍 2=回放
    pub last_mode: u8,
    /// 上次是否钉在桌面
    pub last_pinned: bool,
    /// 随系统自启动
    pub auto_start: bool,
}

impl Default for Settings {
    fn default() -> Self {
        // 默认根目录：图片\Screenshots；Burst/Replay 由 save_root 派生，不再单独存
        let base = crate::log::pictures_dir().join("Screenshots");
        Self {
            enabled: true,
            save_root: base.to_string_lossy().into_owned(),
            burst_duration: 3.0,
            burst_fps: 3,
            replay_seconds: 6.0,
            replay_fps: 30,
            replay_max_height: 720,
            minimize_to_tray: true,
            hotkey_vk: 0x2C,
            hotkey_enabled: true,
            gamepad_button: 0x0020,
            gamepad_enabled: true,
            widget_enabled: false,
            widget_opacity: 0.85,
            window_x: None,
            window_y: None,
            last_mode: 0,
            last_pinned: false,
            auto_start: false,
        }
    }
}

impl Settings {
    /// 普通截图目录 = 根目录
    pub fn screenshot_folder(&self) -> String {
        self.save_root.clone()
    }
    /// 连拍目录 = 根目录\Burst
    pub fn burst_folder(&self) -> String {
        std::path::Path::new(&self.save_root)
            .join("Burst")
            .to_string_lossy()
            .into_owned()
    }
    /// 回放目录 = 根目录\Replay
    pub fn replay_folder(&self) -> String {
        std::path::Path::new(&self.save_root)
            .join("Replay")
            .to_string_lossy()
            .into_owned()
    }

    pub fn path() -> PathBuf {
        crate::log::data_dir().join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let text = text.trim_start_matches('\u{feff}');
                // 先解析成通用 JSON，取出旧版遗留字段用于迁移 save_root
                let legacy_raw: Option<serde_json::Value> = serde_json::from_str(text).ok();
                struct LegacyRoots(Option<String>);
                impl LegacyRoots {
                    fn get(&self) -> Option<String> {
                        self.0.clone()
                    }
                }
                let legacy_roots = {
                    let mut root = None;
                    if let Some(v) = &legacy_raw {
                        // 优先 screenshot_folder（截图目录=根），其次 burst_folder 去尾部 \Burst
                        if let Some(sf) = v.get("screenshot_folder").and_then(|x| x.as_str()) {
                            if !sf.trim().is_empty() {
                                root = Some(sf.trim().to_string());
                            }
                        }
                        if root.is_none() {
                            if let Some(bf) = v.get("burst_folder").and_then(|x| x.as_str()) {
                                if !bf.trim().is_empty() {
                                    let p = std::path::Path::new(bf.trim());
                                    root = p.parent().map(|pp| pp.to_string_lossy().into_owned());
                                }
                            }
                        }
                    }
                    LegacyRoots(root)
                };
                // 注意：struct 带 #[serde(default)]，缺失的 save_root 会被填成默认非空值，
                // 所以不能用 is_empty() 判断「是不是老配置」，要看原 JSON 里到底有没有这个键。
                let had_save_root = legacy_raw
                    .as_ref()
                    .and_then(|v| v.get("save_root"))
                    .and_then(|x| x.as_str())
                    .map(|x| !x.trim().is_empty())
                    .unwrap_or(false);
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
                        s.replay_seconds = ((s.replay_seconds.clamp(3.0, 15.0) / 3.0).round()
                            * 3.0)
                            .clamp(3.0, 15.0);
                        // 回放帧率固定 30/60 两档
                        s.replay_fps = match s.replay_fps {
                            v if v <= 45 => 30,
                            _ => 60,
                        };
                        // 回放画质只允许 原画(0) / 1080 / 720 三档
                        s.replay_max_height = match s.replay_max_height {
                            0 => 0,
                            v if v <= 900 => 720,
                            _ => 1080,
                        };
                        if s.hotkey_vk == 0 {
                            s.hotkey_vk = d.hotkey_vk;
                        }
                        if !had_save_root {
                            // 旧版配置没有 save_root：从 screenshot_folder / burst_folder 推导根目录
                            let legacy = legacy_roots.get();
                            if let Some(root) = legacy {
                                s.save_root = root;
                            } else {
                                s.save_root = d.save_root;
                            }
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
                // 原子写：先写临时文件再改名。否则写到一半崩溃会留下截断的 JSON，
                // 下次启动解析失败 → 整份配置（目录/热键）被回落成默认值。
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let tmp = path.with_extension("json.tmp");
                let res = std::fs::write(&tmp, &text).and_then(|_| std::fs::rename(&tmp, &path));
                if let Err(e) = res {
                    let _ = std::fs::remove_file(&tmp);
                    crate::log::warn(&format!("保存配置失败: {e}"));
                }
            }
            Err(e) => crate::log::warn(&format!("序列化配置失败: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_ui_tiers() {
        let s = Settings::default();
        assert_eq!(s.replay_fps, 30);
        assert_eq!(s.replay_max_height, 720);
        assert_eq!(s.burst_fps, 3);
        assert!(s.save_root.contains("Screenshots"));
        assert!(s.burst_folder().ends_with("Burst"));
        assert!(s.replay_folder().ends_with("Replay"));
    }

    #[test]
    fn serde_roundtrip_preserves_fields() {
        let s = Settings::default();
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(s, back);
    }
}
