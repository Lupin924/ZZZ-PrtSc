# ZZZ 截图 · Rust 版

ZZZ-PrtSc 的 Rust 重写版：原生轻量、启动快、内存占用低，界面为 WebView2（HTML/CSS/JS）渲染的「绝区零」配色半透明玻璃面板。

## 功能

- 单张截图（PrintScreen / 自定义键盘热键 / 手柄按键，均可同时生效）
- 手柄三通道：XInput（Xbox 系）、winmm（老式手柄）、Raw Input HID（PS5 DualSense / DualSense Edge / PS4 DualShock 4，USB 与蓝牙均可），设置里能看到「手柄状态」确认是否已识别
- 连拍：张数 = 连拍时长 × 连拍频率
- 即时回放：切换回放模式后手动开启缓存，按热键保存最近一段为 MP4（需 ffmpeg 在 PATH）
- 截图/连拍/回放目录各自独立，可一键打开
- 标题栏「钉住」：置顶常驻 + 从任务栏与 Alt+Tab 消失 + 锁定拖动 + 最小化/关闭失效（再点一次取消）
- 最小化到系统托盘

## 构建

需要 Rust（GNU 工具链）与 MinGW，以及 WebView2 运行时（Win10/11 一般已内置）。

```bat
set PATH=%USERPROFILE%\.cargo\bin;C:\msys64\mingw64\bin;%PATH%
cd rust\zzz_prtsc
cargo +stable-x86_64-pc-windows-gnu build --release
```

产物：`target\release\zzz_prtsc.exe`，**必须与 `WebView2Loader.dll` 同目录**（`build.rs` 会自动从 `vendor/` 复制）。

## 运行

直接运行 `zzz_prtsc.exe`。首次运行会在同目录生成 `settings.json`，可在界面「设置」中调整。

## 目录

- `src/` 源码（capture 截图/回放、hotkey 三通道热键、gamepad 手柄、tray 托盘、webui 窗口与 IPC、settings 配置、ui 前端）
- `assets/` 应用图标与资源
- `vendor/` 运行期依赖 `WebView2Loader.dll`
