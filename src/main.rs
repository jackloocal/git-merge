// Windows x64 原生入口；不启动 WebView，不使用 shell。
// release 构建为 GUI 子系统：双击/启动不产生控制台黑窗口；
// 致命启动错误（如第二个实例占用数据目录）写入诊断日志并用系统消息框提示，避免静默退出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use gitflow_manager::app::RunOptions;
use gitflow_manager::diag;
use gitflow_manager::native_window::RendererPreference;

#[derive(Debug, Default, PartialEq, Eq)]
struct CliArgs {
    data_dir: Option<String>,
    git_path: String,
    renderer: Option<RendererPreference>,
    no_renderer_fallback: bool,
    console: bool,
    show_help: bool,
    show_version: bool,
}

fn parse_cli_args<I>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = String>,
{
    let mut parsed = CliArgs::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        if arg == "--console" {
            parsed.console = true;
        } else if arg == "--no-renderer-fallback" {
            parsed.no_renderer_fallback = true;
        } else if arg == "-h" || arg == "--help" {
            parsed.show_help = true;
        } else if arg == "-V" || arg == "--version" {
            parsed.show_version = true;
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            if val.is_empty() {
                return Err("--data-dir 不能为空".into());
            }
            parsed.data_dir = Some(val.to_string());
        } else if arg == "--data-dir" {
            let val = it.next().ok_or_else(|| "--data-dir 缺少路径参数".to_string())?;
            if val.is_empty() {
                return Err("--data-dir 不能为空".into());
            }
            parsed.data_dir = Some(val);
        } else if let Some(val) = arg.strip_prefix("--git-path=") {
            parsed.git_path = val.to_string();
        } else if arg == "--git-path" {
            let val = it.next().ok_or_else(|| "--git-path 缺少路径参数".to_string())?;
            parsed.git_path = val;
        } else if let Some(val) = arg.strip_prefix("--renderer=") {
            let pref = RendererPreference::parse(val)
                .ok_or_else(|| format!("不支持的渲染器选项 '{val}'（可选: auto, femtovg, software）"))?;
            parsed.renderer = Some(pref);
        } else if arg == "--renderer" {
            let val = it.next().ok_or_else(|| "--renderer 缺少参数（可选: auto, femtovg, software）".to_string())?;
            let pref = RendererPreference::parse(&val)
                .ok_or_else(|| format!("不支持的渲染器选项 '{val}'（可选: auto, femtovg, software）"))?;
            parsed.renderer = Some(pref);
        } else {
            return Err(format!("未知命令行参数: {arg}（使用 --help 查看帮助）"));
        }
    }
    Ok(parsed)
}

fn help_text() -> String {
    format!(
        "GitFlow Manager v{}\n\n\
         用法: gitflow-manager.exe [选项]\n\n\
         选项:\n\
           --data-dir <PATH>        指定数据目录（默认 %LOCALAPPDATA%\\GitFlowManager）\n\
           --git-path <PATH>        指定 git.exe 路径\n\
           --renderer <MODE>        渲染模式: auto | femtovg | software\n\
           --no-renderer-fallback   禁用自动软件渲染回退\n\
           --console                附加或开启控制台输出实时诊断日志\n\
           -V, --version            显示版本号\n\
           -h, --help               显示此帮助",
        env!("CARGO_PKG_VERSION")
    )
}

fn emit_cli_info(text: &str) {
    let suppress_dialog = std::env::var("GFM_NO_ERROR_DIALOG").ok().as_deref() == Some("1");
    if cfg!(debug_assertions) || suppress_dialog || diag::try_attach_parent_console() {
        println!("{text}");
    } else {
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK, MessageBoxW};
            let wide_text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            let title: Vec<u16> = "GitFlow Manager".encode_utf16().chain(std::iter::once(0)).collect();
            MessageBoxW(std::ptr::null_mut(), wide_text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONINFORMATION);
        }
    }
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli_args(raw_args.clone()) {
        Ok(c) => c,
        Err(msg) => {
            diag::init_early(cfg!(debug_assertions) || raw_args.iter().any(|a| a == "--console"));
            if raw_args.iter().any(|a| a == "--console") {
                diag::attach_or_alloc_console();
            }
            let log_path = diag::write_startup_failure_log(&msg);
            let mut full = format!("GitFlow Manager 启动参数错误：{msg}");
            if let Some(p) = log_path {
                full.push_str(&format!("\n\n诊断日志：{}", p.display()));
            }
            diag::show_error_box("GitFlow Manager", &full);
            std::process::exit(2);
        }
    };

    if cli.console {
        diag::attach_or_alloc_console();
    }

    if cli.show_version {
        emit_cli_info(&format!("GitFlow Manager {}", env!("CARGO_PKG_VERSION")));
        return;
    }
    if cli.show_help {
        emit_cli_info(&help_text());
        return;
    }

    let stderr_env = std::env::var("GFM_LOG_STDERR").ok().as_deref() == Some("1");
    let mirror_stderr = cfg!(debug_assertions) || cli.console || stderr_env;
    diag::init_early(mirror_stderr);
    diag::info("boot", &format!("命令行参数: {:?}", raw_args));

    let opts = RunOptions {
        explicit_data_dir: cli.data_dir,
        git_path: cli.git_path,
        renderer: cli.renderer,
        no_renderer_fallback: cli.no_renderer_fallback,
        mirror_stderr,
        pass_console: cli.console,
    };

    if let Err(e) = gitflow_manager::app::run_with_options(opts) {
        let err_str = e.to_string();
        let log_path = diag::write_startup_failure_log(&err_str);
        let mut msg = format!("GitFlow Manager 启动失败：{err_str}");
        if let Some(p) = log_path {
            msg.push_str(&format!("\n\n诊断日志：{}", p.display()));
        }
        if err_str.contains("UI") || err_str.contains("后端") || err_str.contains("OpenGL") {
            msg.push_str("\n\n提示：可尝试命令行运行 `gitflow-manager.exe --renderer=software --console` 排查。");
        }
        diag::show_error_box("GitFlow Manager", &msg);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_supported_cli_flags() {
        let parsed = parse_cli_args(
            [
                "--data-dir",
                "C:\\Temp\\gfm",
                "--git-path=C:\\Git\\git.exe",
                "--renderer=software",
                "--console",
                "--no-renderer-fallback",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();

        assert_eq!(parsed.data_dir.as_deref(), Some("C:\\Temp\\gfm"));
        assert_eq!(parsed.git_path, "C:\\Git\\git.exe");
        assert_eq!(parsed.renderer, Some(RendererPreference::Software));
        assert!(parsed.console);
        assert!(parsed.no_renderer_fallback);
        assert!(!parsed.show_help);
        assert!(!parsed.show_version);
    }

    #[test]
    fn rejects_invalid_renderer_and_unknown_flags() {
        assert!(parse_cli_args(["--renderer=metal".to_string()]).is_err());
        assert!(parse_cli_args(["--data-dir".to_string()]).is_err());
        assert!(parse_cli_args(["--unknown-flag".to_string()]).is_err());
        assert!(parse_cli_args(["--help".to_string()]).unwrap().show_help);
        assert!(parse_cli_args(["-V".to_string()]).unwrap().show_version);
    }
}
