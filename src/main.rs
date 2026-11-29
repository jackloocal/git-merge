// Windows x64 原生入口；不启动 WebView，不使用 shell。
// release 构建为 GUI 子系统：双击/启动不产生控制台黑窗口；
// 致命启动错误（如第二个实例占用数据目录）改用系统消息框提示，避免静默退出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Err(e) = gitflow_manager::app::run(None, "") {
        fatal(&format!("GitFlow Manager 启动失败：{e}"));
        std::process::exit(1);
    }
}

/// 启动期致命错误：release 下弹原生错误框；debug 下仍写 stderr 便于诊断。
fn fatal(msg: &str) {
    #[cfg(not(debug_assertions))]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
        let title: Vec<u16> = "GitFlow Manager".encode_utf16().chain(std::iter::once(0)).collect();
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
    #[cfg(debug_assertions)]
    {
        eprintln!("{msg}");
    }
}
