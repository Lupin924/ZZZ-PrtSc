#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! ZZZ 截图工具 — Rust + WebView2 重构版
//! 后端（截图/热键/手柄/回放/托盘）为原生 Rust；前端为 HTML/CSS/JS，经 wry(WebView2) 渲染。
mod capture;
mod gamepad;
mod hotkey;
mod log;
mod settings;
mod tray;
mod webui;

fn main() {
    log::info("ZZZ 截图工具 (Rust/WebView2) 启动");
    // 带 --shot / --burst / --replay 参数时走轻量命令行模式，不打开 GUI。
    if capture::try_run_cli() {
        return;
    }
    if let Err(e) = webui::run() {
        log::error(&format!("启动失败: {e}"));
        eprintln!("启动失败: {e}");
    }
}
