//! 构建脚本：
//! 1) 把 WebView2Loader.dll 复制到 exe 同目录（wry 动态链接，启动即需要）。
//! 2) 用 windres 把 assets/app.rc（内含 app.ico）编译成资源对象并链接进 exe，作为正式文件图标。
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=vendor/WebView2Loader.dll");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon_b64.txt");

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());

    // ---- 1) 复制 WebView2Loader.dll 到 exe 同级 ----
    let src = manifest.join("vendor").join("WebView2Loader.dll");
    let out = match std::env::var("OUT_DIR") {
        Ok(o) => PathBuf::from(o),
        Err(_) => return,
    };

    if src.exists() {
        let mut dest_dir: Option<PathBuf> = None;
        for anc in out.ancestors() {
            if let Some(name) = anc.file_name().and_then(|n| n.to_str()) {
                if name == "release" || name == "debug" {
                    dest_dir = Some(anc.to_path_buf());
                    break;
                }
            }
        }
        if let Some(dir) = dest_dir {
            let dst = dir.join("WebView2Loader.dll");
            if let Err(e) = std::fs::copy(&src, &dst) {
                println!("cargo:warning=复制 WebView2Loader.dll 失败: {e}");
            }
        }
    } else {
        println!("cargo:warning=未找到 vendor/WebView2Loader.dll");
    }

    // ---- 2) 编译并链接应用图标资源 ----
    let rc = manifest.join("assets").join("app.rc");
    let ico = manifest.join("assets").join("app.ico");
    if rc.exists() && ico.exists() {
        let obj = out.join("app_icon.res.o");
        let target = std::env::var("TARGET").unwrap_or_default();
        let pe = if target.contains("aarch64") {
            "pe-aarch64"
        } else if target.contains("x86_64") {
            "pe-x86-64"
        } else {
            "pe-i386"
        };
        let status = Command::new("windres")
            .current_dir(manifest.join("assets"))
            .arg("-i")
            .arg(&rc)
            .arg("-o")
            .arg(&obj)
            .arg("-O")
            .arg("coff")
            .arg(format!("--target={pe}"))
            .status();
        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg={}", obj.display());
            }
            Ok(s) => println!(
                "cargo:warning=windres 返回 {}，将使用默认图标",
                s.code().unwrap_or(-1)
            ),
            Err(e) => println!("cargo:warning=未找到 windres（{e}），将使用默认图标"),
        }
    }
}
