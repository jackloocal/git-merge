//! 运行诊断日志、环境采集、panic hook 与 Win32 未处理异常（SEH）捕获。
//!
//! 两阶段落盘设计：
//! - Phase 1（未取得 instance.lock 前）：日志先缓存在内存环形队列与待刷盘缓冲中；
//!   若启动在此阶段失败，则把缓冲与错误写入 `%TEMP%\GitFlowManager-logs\startup-error-*.log`，
//!   绝不触碰数据目录。
//! - Phase 2（取得 instance.lock 后）：调用 `attach_session_log` 打开 `logs\app-YYYYMMDD.log`，
//!   将 Phase 1 缓冲一次性刷入，并在崩溃时把最近 256 条事件写入 `logs\crash-*.log`。
//! 所有写入文本在格式化前均经过 `crate::error::redact` 脱敏。

use crate::error::{GfmError, Result, redact};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg_attr(test, allow(unused_imports))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Instant, SystemTime};

const RING_CAPACITY: usize = 256;
const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;
const KEEP_ROTATED_LOGS: usize = 14;

#[cfg_attr(test, allow(dead_code))]
static INIT_ONCE: Once = Once::new();
#[cfg_attr(test, allow(dead_code))]
static PANIC_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static DIAG: OnceLock<Mutex<DiagInner>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct EnvInfo {
    pub os_version: String,
    pub arch: &'static str,
    pub is_rdp: bool,
    pub gpu_adapters: Vec<String>,
    pub exe_path: String,
    pub cwd: String,
    pub local_app_data: String,
}

struct DiagInner {
    boot_t0: Instant,
    ring: VecDeque<String>,
    buffered_for_file: Vec<String>,
    file: Option<File>,
    log_path: Option<PathBuf>,
    crash_dir: PathBuf,
    mirror_stderr: bool,
    ui_init_pending_path: Option<PathBuf>,
    active_renderer: String,
}

impl DiagInner {
    fn new(mirror_stderr: bool) -> Self {
        Self {
            boot_t0: Instant::now(),
            ring: VecDeque::with_capacity(RING_CAPACITY),
            buffered_for_file: Vec::new(),
            file: None,
            log_path: None,
            crash_dir: default_temp_logs_dir(),
            mirror_stderr,
            ui_init_pending_path: None,
            active_renderer: "unknown".to_string(),
        }
    }

    fn push_line(&mut self, line: &str) {
        if self.ring.len() >= RING_CAPACITY {
            self.ring.pop_front();
        }
        self.ring.push_back(line.to_string());

        if let Some(f) = self.file.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
            let _ = f.flush();
        } else {
            self.buffered_for_file.push(line.to_string());
        }

        if self.mirror_stderr {
            eprintln!("{line}");
        }
    }
}

fn default_temp_logs_dir() -> PathBuf {
    std::env::temp_dir().join("GitFlowManager-logs")
}

fn state() -> &'static Mutex<DiagInner> {
    DIAG.get_or_init(|| Mutex::new(DiagInner::new(cfg!(debug_assertions))))
}

#[derive(Clone, Copy)]
struct LocalStamp {
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    millis: u16,
}

impl LocalStamp {
    fn now() -> Self {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        unsafe { GetLocalTime(&mut st) };
        Self {
            year: st.wYear,
            month: st.wMonth,
            day: st.wDay,
            hour: st.wHour,
            minute: st.wMinute,
            second: st.wSecond,
            millis: st.wMilliseconds,
        }
    }

    fn date_compact(self) -> String {
        format!("{:04}{:02}{:02}", self.year, self.month, self.day)
    }

    fn datetime_compact(self) -> String {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}-{:03}",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }

    fn full_timestamp(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }

    fn hms(self) -> String {
        format!("{:02}:{:02}:{:02}", self.hour, self.minute, self.second)
    }
}

/// 返回本地当前 `HH:MM:SS` 时间戳字符串（供 UI 实时日志行前缀使用）。
pub fn local_time_hms() -> String {
    LocalStamp::now().hms()
}

fn current_tid() -> u32 {
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn format_log_line(stamp: LocalStamp, elapsed_ms: u128, level: &str, scope: &str, tid: u32, msg: &str) -> String {
    let safe_msg = redact(msg).replace(['\r', '\n'], " | ");
    format!(
        "[{}] [+{}ms] [{}] [{}] [tid:{}] {}",
        stamp.full_timestamp(),
        elapsed_ms,
        level,
        scope,
        tid,
        safe_msg
    )
}

/// 初始化早期日志与崩溃捕获（幂等；仅在非单元测试下注册全局 panic/SEH hook）。
pub fn init_early(mirror_stderr: bool) {
    if let Ok(mut inner) = state().lock() {
        inner.mirror_stderr = mirror_stderr;
    }
    #[cfg(not(test))]
    INIT_ONCE.call_once(|| {
        install_panic_hook();
        install_seh_filter();
    });
}

/// 在取得 `instance.lock` 之后调用：打开当日会话日志文件并刷入 Phase-1 缓冲。
pub fn attach_session_log(logs_dir: &Path, boot_id: &str) -> std::io::Result<PathBuf> {
    let stamp = LocalStamp::now();
    let (path, mut file) = open_session_log_file(logs_dir, &stamp.date_compact())?;
    let banner = format!(
        "========== GitFlow Manager v{} | pid={} | boot_id={} | started={} ==========",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        redact(boot_id),
        stamp.full_timestamp()
    );
    writeln!(file, "{banner}")?;

    if let Ok(mut inner) = state().lock() {
        for line in inner.buffered_for_file.drain(..) {
            writeln!(file, "{line}")?;
        }
        file.flush()?;
        inner.file = Some(file);
        inner.log_path = Some(path.clone());
        inner.crash_dir = logs_dir.to_path_buf();
    }

    prune_old_logs(logs_dir, KEEP_ROTATED_LOGS);
    Ok(path)
}

fn open_session_log_file(logs_dir: &Path, date_compact: &str) -> std::io::Result<(PathBuf, File)> {
    std::fs::create_dir_all(logs_dir)?;
    for idx in 0..1000u32 {
        let name = if idx == 0 {
            format!("app-{date_compact}.log")
        } else {
            format!("app-{date_compact}-{idx}.log")
        };
        let candidate = logs_dir.join(name);
        let existing_len = std::fs::metadata(&candidate).map(|m| m.len()).unwrap_or(0);
        if existing_len < MAX_LOG_FILE_BYTES {
            let file = OpenOptions::new().create(true).append(true).open(&candidate)?;
            return Ok((candidate, file));
        }
    }
    let fallback = logs_dir.join(format!("app-{date_compact}-overflow.log"));
    let file = OpenOptions::new().create(true).append(true).open(&fallback)?;
    Ok((fallback, file))
}

/// 保留最近 `keep` 份诊断日志（`app-*.log`、`crash-*.log`、`startup-error-*.log`）；
/// 绝不触碰操作审计日志 `op-*.log`。
pub fn prune_old_logs(logs_dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(logs_dir) else { return };
    let mut app_logs: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    let mut crash_logs: Vec<(SystemTime, String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".log") || name.starts_with("op-") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if name.starts_with("app-") {
            app_logs.push((mtime, name.to_string(), path));
        } else if name.starts_with("crash-") || name.starts_with("startup-error-") {
            crash_logs.push((mtime, name.to_string(), path));
        }
    }

    for group in [&mut app_logs, &mut crash_logs] {
        if group.len() <= keep {
            continue;
        }
        // 新文件排前面（mtime 降序，其次文件名降序），删掉尾部旧文件。
        group.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (_, _, old_path) in group.iter().skip(keep) {
            let _ = std::fs::remove_file(old_path);
        }
    }
}

pub fn log(level: &str, scope: &str, msg: &str) {
    let stamp = LocalStamp::now();
    let tid = current_tid();
    if let Ok(mut inner) = state().lock() {
        let elapsed_ms = inner.boot_t0.elapsed().as_millis();
        let line = format_log_line(stamp, elapsed_ms, level, scope, tid, msg);
        inner.push_line(&line);
    }
}

pub fn info(scope: &str, msg: &str) {
    log("INFO", scope, msg);
}

pub fn warn(scope: &str, msg: &str) {
    log("WARN", scope, msg);
}

pub fn error(scope: &str, msg: &str) {
    log("ERROR", scope, msg);
}

pub fn current_log_path() -> Option<PathBuf> {
    state().lock().ok().and_then(|s| s.log_path.clone())
}

pub fn set_ui_init_pending(path: Option<PathBuf>) {
    if let Ok(mut inner) = state().lock() {
        inner.ui_init_pending_path = path;
    }
}

pub fn set_active_renderer(name: &str) {
    if let Ok(mut inner) = state().lock() {
        inner.active_renderer = name.to_string();
    }
}

/// 写出启动失败诊断日志：若已 attach 会话日志则追加并返回会话日志路径；
/// 否则写入 `%TEMP%\GitFlowManager-logs\startup-error-*.log`。
pub fn write_startup_failure_log(err_msg: &str) -> Option<PathBuf> {
    error("boot", &format!("启动失败: {err_msg}"));
    let (attached, crash_dir, ring_snapshot, renderer) = {
        let Ok(inner) = state().lock() else {
            return None;
        };
        (
            inner.log_path.clone(),
            inner.crash_dir.clone(),
            inner.ring.iter().cloned().collect::<Vec<_>>(),
            inner.active_renderer.clone(),
        )
    };
    if let Some(p) = attached {
        return Some(p);
    }
    write_startup_error_file(&crash_dir, &renderer, err_msg, &ring_snapshot).ok()
}

fn write_startup_error_file(
    dir: &Path,
    renderer: &str,
    err_msg: &str,
    ring_snapshot: &[String],
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = LocalStamp::now();
    let path = dir.join(format!(
        "startup-error-{}-pid{}.log",
        stamp.datetime_compact(),
        std::process::id()
    ));
    let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&path)?;
    writeln!(f, "GitFlow Manager Startup Error")?;
    writeln!(f, "version: {}", env!("CARGO_PKG_VERSION"))?;
    writeln!(f, "pid: {}", std::process::id())?;
    writeln!(f, "time: {}", stamp.full_timestamp())?;
    writeln!(f, "renderer: {}", redact(renderer))?;
    writeln!(f, "error: {}", redact(err_msg))?;
    writeln!(f, "\n--- Recent Events ({}) ---", ring_snapshot.len())?;
    for line in ring_snapshot {
        writeln!(f, "{line}")?;
    }
    f.flush()?;
    Ok(path)
}

/// 启动期或崩溃期系统错误提示框：
/// 环境变量 `GFM_NO_ERROR_DIALOG=1` 或测试环境下只写 stderr，不阻塞弹窗。
pub fn show_error_box(title: &str, msg: &str) {
    let suppress_dialog = cfg!(test)
        || std::env::var("GFM_NO_ERROR_DIALOG")
            .ok()
            .as_deref()
            == Some("1");
    if suppress_dialog || cfg!(debug_assertions) {
        eprintln!("[{title}] {msg}");
        return;
    }
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let text: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
        let caption: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 附加到父控制台；若双击启动没有父控制台，则分配一个新的控制台窗口。
pub fn attach_or_alloc_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole};
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            let _ = AllocConsole();
        }
    }
}

/// 在仅 CLI 信息输出（`--help` / `--version`）时尝试附加父控制台，返回是否成功。
pub fn try_attach_parent_console() -> bool {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
}

/// 使用 Windows 资源管理器打开目录。
pub fn open_directory_in_explorer(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let op: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let target: Vec<u16> = dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let rc = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if (rc as isize) <= 32 {
        return Err(GfmError::Config(format!(
            "无法在资源管理器中打开目录 {}（错误码 {}）",
            dir.display(),
            rc as isize
        )));
    }
    Ok(())
}

/// 采集系统与显示环境信息（真实 OS 版本、RDP 会话、活动显卡适配器）。
pub fn collect_env_info() -> EnvInfo {
    let os_version = read_windows_version().unwrap_or_else(|| "Windows (unknown)".to_string());
    let is_rdp = unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows_sys::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION,
        ) != 0
    };
    let gpu_adapters = enumerate_display_adapters();
    let exe_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<unknown>".to_string());
    let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| "<missing>".to_string());

    EnvInfo {
        os_version,
        arch: std::env::consts::ARCH,
        is_rdp,
        gpu_adapters,
        exe_path,
        cwd,
        local_app_data,
    }
}

/// 判定是否为无硬件 GL 或微软基础显示适配器环境。
pub fn is_software_display_adapter(adapters: &[String]) -> bool {
    if adapters.is_empty() {
        return true;
    }
    adapters.iter().all(|name| {
        let low = name.to_ascii_lowercase();
        low.contains("microsoft basic display")
            || low.contains("microsoft basic render")
            || low.contains("microsoft remote display")
    })
}

fn read_windows_version() -> Option<String> {
    #[repr(C)]
    struct OsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }
    type RtlGetVersionFn = unsafe extern "system" fn(*mut OsVersionInfoW) -> i32;

    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    unsafe {
        let ntdll: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(ntdll.as_ptr());
        if hmod.is_null() {
            return None;
        }
        let proc = GetProcAddress(hmod, b"RtlGetVersion\0".as_ptr())?;
        let rtl_get_version: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = OsVersionInfoW {
            dw_os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0; 128],
        };
        if rtl_get_version(&mut info) == 0 {
            Some(format!(
                "Windows {}.{}.{}",
                info.dw_major_version, info.dw_minor_version, info.dw_build_number
            ))
        } else {
            None
        }
    }
}

fn enumerate_display_adapters() -> Vec<String> {
    use windows_sys::Win32::Graphics::Gdi::{
        DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, EnumDisplayDevicesW,
    };
    let mut adapters = Vec::new();
    for idx in 0..8u32 {
        let mut dev = DISPLAY_DEVICEW::default();
        dev.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
        let ok = unsafe { EnumDisplayDevicesW(std::ptr::null(), idx, &mut dev, 0) };
        if ok == 0 {
            break;
        }
        if dev.StateFlags & DISPLAY_DEVICE_ACTIVE == 0 {
            continue;
        }
        let end = dev
            .DeviceString
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(dev.DeviceString.len());
        let name = String::from_utf16_lossy(&dev.DeviceString[..end])
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        if dev.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0 {
            adapters.push(format!("{name} (primary)"));
        } else {
            adapters.push(name);
        }
    }
    adapters
}

#[cfg(not(test))]
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if PANIC_IN_PROGRESS.swap(true, Ordering::SeqCst) {
            default_hook(info);
            return;
        }
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let backtrace = std::backtrace::Backtrace::force_capture();

        let (crash_dir, ring_snapshot, renderer, pending_ui) = {
            if let Ok(mut inner) = state().lock() {
                let stamp = LocalStamp::now();
                let line = format_log_line(
                    stamp,
                    inner.boot_t0.elapsed().as_millis(),
                    "FATAL",
                    "panic",
                    current_tid(),
                    &format!("thread={thread_name} location={location} payload={payload}"),
                );
                inner.push_line(&line);
                (
                    inner.crash_dir.clone(),
                    inner.ring.iter().cloned().collect::<Vec<_>>(),
                    inner.active_renderer.clone(),
                    inner.ui_init_pending_path.clone(),
                )
            } else {
                (default_temp_logs_dir(), Vec::new(), "unknown".to_string(), None)
            }
        };

        let crash_path = write_crash_file(
            &crash_dir,
            "crash",
            &renderer,
            &format!("thread={thread_name} location={location} payload={payload}"),
            &ring_snapshot,
            Some(&format!("{backtrace}")),
        )
        .ok();

        let mut user_msg = format!(
            "GitFlow Manager 发生致命异常（panic）并已中止。\n\n位置：{location}\n原因：{}",
            redact(&payload)
        );
        if let Some(p) = &crash_path {
            user_msg.push_str(&format!("\n\n崩溃日志：{}", p.display()));
        }
        if pending_ui.is_some() {
            user_msg.push_str(
                "\n\n检测到界面渲染初始化异常，重新打开软件将自动切换为软件渲染模式；也可使用 `--renderer=software` 启动。",
            );
        }
        show_error_box("GitFlow Manager", &user_msg);
        default_hook(info);
    }));
}

#[cfg(not(test))]
fn install_seh_filter() {
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(
            seh_exception_filter,
        ));
    }
}

#[cfg(not(test))]
unsafe extern "system" fn seh_exception_filter(
    exception_info: *const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS,
) -> i32 {
    use windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_CONTINUE_SEARCH;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };

    let (code, addr) = if !exception_info.is_null() {
        let rec = unsafe { (*exception_info).ExceptionRecord };
        if !rec.is_null() {
            unsafe { ((*rec).ExceptionCode as u32, (*rec).ExceptionAddress as usize) }
        } else {
            (0, 0)
        }
    } else {
        (0, 0)
    };

    let mut module_name = String::from("<unknown>");
    if addr != 0 {
        let mut hmod = std::ptr::null_mut();
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                addr as *const u16,
                &mut hmod,
            )
        };
        if ok != 0 && !hmod.is_null() {
            let mut buf = [0u16; 520];
            let n = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) };
            if n > 0 {
                module_name = String::from_utf16_lossy(&buf[..n as usize]);
            }
        }
    }

    // 使用 try_lock 避免在持有 DIAG 锁时触发异常造成死锁。
    let (crash_dir, ring_snapshot, renderer) = match DIAG.get().and_then(|m| m.try_lock().ok()) {
        Some(inner) => (
            inner.crash_dir.clone(),
            inner.ring.iter().cloned().collect::<Vec<_>>(),
            inner.active_renderer.clone(),
        ),
        None => (default_temp_logs_dir(), Vec::new(), "unknown".to_string()),
    };

    let summary = format!(
        "Unhandled Win32 SEH exception: code=0x{code:08X} addr=0x{addr:016X} module={module_name}"
    );
    let _ = write_crash_file(&crash_dir, "crash-seh", &renderer, &summary, &ring_snapshot, None);
    EXCEPTION_CONTINUE_SEARCH
}

fn write_crash_file(
    dir: &Path,
    prefix: &str,
    renderer: &str,
    summary: &str,
    ring_snapshot: &[String],
    backtrace: Option<&str>,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = LocalStamp::now();
    let path = dir.join(format!(
        "{prefix}-{}-pid{}.log",
        stamp.datetime_compact(),
        std::process::id()
    ));
    let mut f = OpenOptions::new().create(true).write(true).truncate(true).open(&path)?;
    writeln!(f, "GitFlow Manager Crash Report")?;
    writeln!(f, "version: {}", env!("CARGO_PKG_VERSION"))?;
    writeln!(f, "pid: {}", std::process::id())?;
    writeln!(f, "time: {}", stamp.full_timestamp())?;
    writeln!(f, "renderer: {}", redact(renderer))?;
    writeln!(f, "summary: {}", redact(summary))?;
    writeln!(f, "\n--- Recent Events ({}) ---", ring_snapshot.len())?;
    for line in ring_snapshot {
        writeln!(f, "{line}")?;
    }
    if let Some(bt) = backtrace {
        writeln!(f, "\n--- Backtrace ---\n{}", redact(bt))?;
    }
    f.flush()?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("gfm-diag-{name}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redacts_secrets_in_formatted_log_and_startup_error() {
        let dir = temp_test_dir("redact");
        let stamp = LocalStamp::now();
        let raw = "fetch https://alice:s3cr3t@git.example.com/repo.git?access_token=tok123\nsecond";
        let line = format_log_line(stamp, 42, "ERROR", "git", 9, raw);
        assert!(!line.contains("s3cr3t"), "{line}");
        assert!(!line.contains("tok123"), "{line}");
        assert!(line.contains("<redacted>@git.example.com"), "{line}");
        assert!(line.contains(" | second"), "{line}");

        let err_file = write_startup_error_file(
            &dir,
            "femtovg",
            "https://u:pw999@host/r.git",
            &[line.clone()],
        )
        .unwrap();
        let content = std::fs::read_to_string(&err_file).unwrap();
        assert!(!content.contains("pw999"), "{content}");
        assert!(content.contains("<redacted>@host"), "{content}");

        let crash_file = write_crash_file(
            &dir,
            "crash",
            "femtovg",
            "panic at https://u:tok999@host/repo.git",
            &[line],
            Some("stack frame 1"),
        )
        .unwrap();
        let crash_content = std::fs::read_to_string(&crash_file).unwrap();
        assert!(!crash_content.contains("tok999"), "{crash_content}");
        assert!(crash_content.contains("Backtrace"), "{crash_content}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase1_buffer_flushes_to_session_log_and_preserves_op_logs() {
        let dir = temp_test_dir("flush");
        let mut inner = DiagInner::new(false);
        inner.push_line("line-1");
        inner.push_line("line-2");
        let (path, mut file) = open_session_log_file(&dir, "20261202").unwrap();
        for l in inner.buffered_for_file.drain(..) {
            writeln!(file, "{l}").unwrap();
        }
        file.flush().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("line-1"));
        assert!(text.contains("line-2"));

        // 创建 18 个 app 日志、16 个 crash 日志，以及 2 个 op 日志
        let op_a = dir.join("op-1.log");
        let op_b = dir.join("op-99.log");
        std::fs::write(&op_a, "op1").unwrap();
        std::fs::write(&op_b, "op99").unwrap();
        for i in 1..=18u32 {
            std::fs::write(dir.join(format!("app-202611{i:02}.log")), "a").unwrap();
        }
        for i in 1..=16u32 {
            std::fs::write(dir.join(format!("crash-202611{i:02}-000000.log")), "c").unwrap();
        }

        prune_old_logs(&dir, 14);

        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        let app_cnt = names.iter().filter(|n| n.starts_with("app-")).count();
        let crash_cnt = names.iter().filter(|n| n.starts_with("crash-")).count();
        assert_eq!(app_cnt, 14, "names={names:?}");
        assert_eq!(crash_cnt, 14, "names={names:?}");
        assert!(op_a.exists());
        assert!(op_b.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn software_display_adapter_detection() {
        assert!(is_software_display_adapter(&[]));
        assert!(is_software_display_adapter(&[
            "Microsoft Basic Display Driver (primary)".to_string()
        ]));
        assert!(is_software_display_adapter(&[
            "Microsoft Remote Display Adapter".to_string()
        ]));
        assert!(!is_software_display_adapter(&[
            "Microsoft Basic Display Driver".to_string(),
            "NVIDIA GeForce RTX 4060 (primary)".to_string(),
        ]));
    }
}
