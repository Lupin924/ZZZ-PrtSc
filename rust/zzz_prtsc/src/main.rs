#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! ZZZ 截图工具 — Rust + WebView2 重构版
//! 后端（截图/热键/手柄/回放/托盘）为原生 Rust；前端为 HTML/CSS/JS，经 wry(WebView2) 渲染。
mod autostart;
mod capture;
mod gamepad;
mod hotkey;
mod hwrec;
mod log;
mod settings;
mod single_instance;
mod tray;
mod webui;

fn main() {
    log::info("ZZZ 截图工具 (Rust/WebView2) 启动");

    // 带 --shot / --burst / --replay 参数时走轻量命令行模式，不打开 GUI。
    // 命令行模式不参与单实例检查（否则会和正在运行的 GUI 抢锁）。
    if capture::try_run_cli() {
        return;
    }

    // 单实例守卫：已有实例则激活它的窗口并退出
    if !single_instance::acquire("ZZZ 截图") {
        return;
    }

    // 清掉上次异常退出（被强杀）留下的回放缓存分片，避免长期占盘
    hwrec::cleanup_cache_dir();

    if let Err(e) = webui::run() {
        log::error(&format!("启动失败: {e}"));
        eprintln!("启动失败: {e}");
        std::process::exit(1);
    }
}
