# ZZZ 截图 Rust 版（v2-rust）二次审计报告

> 审计方法借鉴 [rust-anything](https://github.com/erkamyaman/rust-anything)：**「done 不是编译过，而是 gate 过」**。
> 采用其 docs/audit 做法——按互不重叠的文件切分，多个只读审计员逐行读，只出 finding 不出 fix，标 CONFIRMED / PLAUSIBLE / WEAK。
> 审计基线：`v2-rust` @ f8bdb22（v2.1.0）。审计日期：2026-12-09。

## 一、Gate（判据）结果：修复前 → 修复后

| 判据 | 修复前 | 修复后 |
|---|---|---|
| `cargo fmt -- --check` | ❌ 76 处 diff | ✅ 0 |
| `cargo clippy --all-targets -- -D warnings` | ❌ 41 error | ✅ 0 |
| `cargo test` | ❌ 0 个测试 | ✅ 8 个，全过 |
| unsafe 带 `// SAFETY:` | ❌ 44 处 unsafe / 0 注释 | ✅ 全部补齐 |
| 无 `unwrap/expect/panic/unimplemented!` | 17 个 unwrap（全在 hotkey.rs 的 `Mutex::lock().unwrap()`） | ⚠️ 未改（见待办） |

构建：`cargo build --release` 通过（增量约 4 分钟）。工具链 stable-x86_64-pc-windows-gnu / rustc 1.100.1。

## 二、本轮已修复（含验证证据）

### A. 工程判据（rust-anything gate）
1. **clippy 41 → 0**：删除 webui 死代码（`clear_clip_children`、未用 extern/const、`Mode::title/hint`），10 处 `let _ = set_*` 去壳，`div_ceil`/`as_chunks`/`into_iter().find` 现代化，`BrowseInfoW` 命名，doc 列表缩进等。
2. **fmt 76 → 0**。
3. **新增 8 个单元测试**（`capture::tests` 2 个验证「按目标 fps 重采样、输出真实时长不加速」；`hwrec::tests` 4 个验证 `segment_args` 的 `-pix_fmt yuv420p`/`-t` 插位/scale 合并；`settings::tests` 2 个验证默认档位与 serde 往返）。
4. **49 处 unsafe 全部补 `// SAFETY:`** 说明（Win32 FFI 句柄来源、缓冲区生命周期、作用域最小化）。

### B. 高危运行期 bug
5. **ffmpeg 孤儿进程（用户反复报「后台一堆 ffmpeg 占 100% CPU」）——根因修复**：
   `hwrec.rs` 新增 Windows **作业对象（Job Object）+ `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`**，所有 ffmpeg（探测/录制/拼接）spawn 后都 `adopt` 进作业。
   **验证**：GUI 缓存中 `ffmpeg=1` → `Stop-Process -Force` 强杀主进程 → 2 秒后 `ffmpeg=0`。无论正常退出、panic=abort、任务管理器强杀，子进程都会被系统连带回收。
6. **`Recorder::save()` 单半片花屏**：改为**至少 2 片才可保存**（丢掉正在写的当前片后仍要有内容）；拼接改为 **spawn + 超时 30s 硬杀 + 失败删除半截 mp4**（原来无超时 `output()` 会永久占用 shared 锁导致 UI 冻结）。
7. **录制目录冲突**：`zzz_prtsc_cache` → `zzz_prtsc_cache_<pid>`；`cleanup_cache_dir()` 改为清理所有 `zzz_prtsc_cache*` / `zzz_prtsc_probe*`。
8. **探测挂死**：`try_candidate` 读 `-progress` 改为**独立线程 + 主线程 `recv_timeout`**（ffmpeg 初始化卡住也不会挂死 detect）；探测目录先清空避免旧片混入误判。
9. **CLI `--replay` 冷启动竞态**：原来固定 `sleep(secs+0.5)` 后 stop，首次无缓存会先同步探测（>10s）导致「回放缓存为空」。改为**先等「编码器就绪 / 首个 ReplayState(target>0)」再计时**。
   **验证**：删 encoder.txt 后 `--replay --secs 5` 共 11s，输出 `replay_...mp4` 5.00s / 1920x1080 / 30fps / yuv420p（ffprobe 确认）。
10. **缓存状态机**：`webui` 收到 `ReplayState{target_ms:0}` 时现在会 `replay_active=false`（原来只清 cache_stat，UI 卡在「缓存中」，保存必报空）。
    **验证**：GUI 开始缓存显示「缓存中 · QSV · GPU 抓屏 / 6.0 of 6s / 29fps」；停止后显示「回放缓存已停止 / 未缓存」，不再卡死。
11. **连拍完成不清进度条**：`Done{"连拍"}` 现在清 `progress`。
12. **配置原子写**：`settings.save()` 改为 `tmp + rename`，避免写一半崩溃导致 JSON 截断、整份配置回落默认。
13. **老配置迁移失效**：`#[serde(default)]` 会把缺失的 `save_root` 填成默认非空值，导致 `is_empty()` 恒 false、迁移死代码。改为看**原 JSON 是否真的存在 `save_root` 键**再决定是否从 `screenshot_folder/burst_folder` 推导。

## 三、待修复（已确认但本轮未改，按严重度）

### P1（影响可靠性/用户体验）
- `webui.rs` 退出看门狗 3s 到点 `process::exit(0)` 绕过 `shutdown()`（[webui.rs:1160-1167](rust/zzz_prtsc/src/webui.rs)），`LoopDestroyed` 亦 `process::exit(0)`（[:1124-1130](rust/zzz_prtsc/src/webui.rs)）→ 托盘残影（ffmpeg 已由作业对象兜住）。建议：watchdog 先调 `shutdown()` 再退出。
- `hwrec.rs` 拼接仍在**持有 SharedRecorder Mutex 的线程里跑**（已加 30s 超时，但锁最长占 30s）。建议：脱离锁、用独立句柄。
- `webui.rs` `pick_folder` 的 `SHBrowseForFolderW` 在主线程同步跑，模态期间事件循环停摆（[:622-677](rust/zzz_prtsc/src/webui.rs)）。
- `webui.rs` `open_folder` 把前端路径原样交 `explorer`、`save_root` 无校验（[:594-618, :512-518](rust/zzz_prtsc/src/webui.rs)）。
- `capture.rs` 分辨率变大时 `BitBlt` 仍成功 → 持续抓裁剪/错尺寸帧，只在 `capture() Err` 才重建 Grabber（[:874-895](rust/zzz_prtsc/src/capture.rs)）。
- `hotkey.rs` `register` 线程在 `HOTKEY_WINDOW==0` 时 `join` 永久阻塞 → 改热键 UI 冻结（[:367-393](rust/zzz_prtsc/src/hotkey.rs)）；`restart_hook` 「查冷却→take→join→spawn」非原子，看门狗与 update 可并发残留重复 hook。

### P2（健壮性/一致性）
- `capture.rs`：`from_raw(...).unwrap_or_else(|| ImageBuffer::new)` 尺寸不符静默存全黑 PNG；`GlobalLock` 失败仍 `SetClipboardData` 且失败时 `mem` 未 `GlobalFree`；`SelectObject` 返回值未校验；`do_burst` 循环内同步跑 3~10s 不轮询 stop；`encode_mp4` 回退 JPG 时半截 `.mp4` 不删；`primary_monitor_rect` 兜底 `0,0`（多屏主屏不在原点时错）。
- `settings.rs`：任一字段类型错 → 整体解析 Err → 全默认（建议逐字段 `#[serde(default)]` + 容错）；归一化（540→720、24→30）与运行期 `apply_setting` 允许 540/24 不一致，需统一。
- `log.rs`：日志无限增长无轮转；`data_dir()` 无进程内缓存，每次 `create_dir_all` + 写删同一 `.write_probe`，多线程并发会互相误判。
- `hotkey.rs`：hook 通道只有时间防抖、无 down/up 配对（长按每 120ms 连拍）；`poll_loop` 不检查 enabled；`register_loop` 每轮 `CreateWindowExW` 退出无 `DestroyWindow`（HWND 泄漏）；17 个 `Mutex::lock().unwrap()` 建议改 `if let Ok`。
- `gamepad.rs`：拔线不检测断连（UI 长期「已连接」）；winmm `SHARE_IDX=8` 硬编码无视 `num_buttons`。
- `tray.rs`：提前 return 不 `DestroyIcon`；托盘缺「设置」「开启/停止」，图标不随模式变色。
- `single_instance.rs`：用 `Global\` 互斥，普通用户无 `SeCreateGlobalPrivilege` 时 `CreateMutexW` 返 NULL 未判空 → 单实例失效（**建议改 `Local\`**）。
- `autostart.rs`：`apply()` 返回 bool 被丢弃，自启失败无提示。
- `main.rs`：`webui::run()` 出错退出码 0。

### 与 Python 版（main 分支）的回归（parity）
- **连拍上限回归**：`do_burst`/CLI 从 Python 的 `min(duration*fps,30)` 改成 `clamp(1,100)`，张数/磁盘/耗时翻数倍 → 建议恢复 30。
- 普通截图 Python 只进剪贴板，Rust 每次必存 `shot_*.png`。
- 配置/日志目录 `%APPDATA%`→`%LOCALAPPDATA%`，旧配置不迁移。
- **通知机制整体缺失**（截图/连拍/回放完成、托盘提示）。
- 托盘缺「⚙设置」「开启/停止」入口。
- `README.md` 全面过时（仍写 CustomTkinter/PyInstaller/DXcam、%APPDATA%、参数范围不符）。

## 四、审计覆盖与验证方式

- 只读审计员切分：`audit-capture` / `audit-hwrec` / `audit-webui` / `audit-input(hotkey+gamepad+tray)` / `audit-parity(对照 main)`，共 5 名。
- 实测环境：Intel HD Graphics 4600（无独显）+ GameViewer 虚拟显示，1920x1080，4 核。涉及 NVENC 的表现仅能说明，无法本机验证（目标机为 4060）。
- GUI 自动化：`rust/tmp_test/gui_test.ps1`（PostMessage 到 `Chrome_RenderWidgetHostHWND`；本 shell 无法移动鼠标）。
- 复现/回归命令见本文各条「验证」。
