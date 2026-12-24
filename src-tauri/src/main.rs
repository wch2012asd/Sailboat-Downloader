//! 帆船 Sailboat v3 桌面入口（Tauri 2）。
//!
//! `--headless <url> [out]`：无界面冒烟下载，退出码报告成败（见 lib::run_smoke_headless）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Chrome/Edge 按 Native Messaging 宿主启动本程序时，第一个参数是扩展 origin
    // （另带 --parent-window=...）：走拉起桩，真正的界面由它作为独立进程启动
    if args.first().is_some_and(|a| a.starts_with("chrome-extension://")) {
        sailboat_downloader_lib::run_native_wake_host();
        return;
    }
    if args.first().is_some_and(|a| a == "--headless") {
        let url = args.get(1).cloned().unwrap_or_default();
        if url.is_empty() {
            eprintln!("用法: sailboat-downloader.exe --headless <url> [输出路径]");
            std::process::exit(2);
        }
        let out = args.get(2).map(std::path::PathBuf::from);
        let code = sailboat_downloader_lib::run_smoke_headless_block(url, out);
        std::process::exit(code);
    }
    sailboat_downloader_lib::run()
}
