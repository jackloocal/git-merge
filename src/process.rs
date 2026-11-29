//! Win32 受管子进程：挂起创建 → 句柄白名单继承 → Job 纳管 → 恢复。
//! 硬规则：任何一步失败 ⇒ 进程绝不以未纳管状态运行。
//! 参数数组直传 CreateProcessW，永不经过 shell。

use crate::error::{GfmError, GitCmdError, Result};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE, SetHandleInformation,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, ResumeThread, STARTUPINFOEXW,
    STARTF_USESTDHANDLES, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
};

pub const STD_TIMEOUT_LOCAL: Duration = Duration::from_secs(15);
pub const STD_TIMEOUT_MERGE: Duration = Duration::from_secs(120);
pub const STD_TIMEOUT_FETCH: Duration = Duration::from_secs(300);
pub const STD_TIMEOUT_PUSH: Duration = Duration::from_secs(300);
pub const STD_TIMEOUT_LSREMOTE: Duration = Duration::from_secs(60);
const WAIT_POLL_MS: u32 = 50;

/// 命令规格。args 不含程序名；cwd 为已核验的仓库路径。
pub struct RunSpec<'a> {
    pub exe: &'a Path,
    pub args: &'a [OsString],
    pub cwd: Option<&'a Path>,
    pub extra_env: &'a [(OsString, OsString)],
    pub read_only: bool,
    pub timeout: Duration,
    /// 取消令牌：由调度器置位，运行器在等待循环中轮询。
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
    /// stdout/stderr 字节上限（超出截断，日志标记）。
    pub output_limit: usize,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub killed_by_job: bool,
    pub elapsed: Duration,
}

struct OwnedHandle(HANDLE);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Windows 命令行序列化：每个参数按 MS 规则加引号并转义反斜杠/引号。
/// 仅供 CreateProcessW 使用，绝不经过 cmd.exe。
fn quote_arg(arg: &OsStr) -> String {
    let s = arg.to_string_lossy();
    if !s.is_empty() && !s.contains(|c: char| c.is_whitespace() || c == '"') {
        return s.into_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in s.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.push_str(&"\\".repeat(backslashes));
            out.push(ch);
            backslashes = 0;
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 清除会重定向仓库/索引/对象库的继承变量，注入 GIT_TERMINAL_PROMPT=0。
/// 以块的 UTF-16 环境字符串返回；调用方必须保证在 CreateProcessW 期间存活。
fn build_environment(extra: &[(OsString, OsString)]) -> Vec<u16> {
    const DROP_KEYS: &[&str] = &[
        "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_NAMESPACE",
        "GIT_EXTERNAL_DIFF", "GIT_TERMINAL_PROMPT",
    ];
    let mut entries: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| {
            let upper = k.to_uppercase();
            !DROP_KEYS.contains(&upper.as_str())
                && !upper.starts_with("GIT_CONFIG")
                && !upper.starts_with("GIT_TRACE")
        })
        .collect();
    for (k, v) in extra {
        entries.push((k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()));
    }
    entries.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
    let mut block = Vec::new();
    for (k, v) in entries {
        if k.contains('=') || k.contains('\0') || v.contains('\0') { continue; }
        block.extend(to_wide(&format!("{k}={v}")));
    }
    block.push(0); // 双 NUL 结尾
    block
}

/// 执行受管子进程。返回 Err(GitCmdError::JobAssignFailed) 时进程已被终止，绝未运行。
pub fn run_managed(spec: &RunSpec<'_>) -> Result<RunOutcome> {
    let exe_wide = to_wide(&spec.exe.to_string_lossy());
    let mut cmdline = quote_arg(&spec.exe.as_os_str());
    for a in spec.args { cmdline.push(' '); cmdline.push_str(&quote_arg(a)); }
    let mut cmd_wide: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
    let env_wide = build_environment(spec.extra_env);
    let cwd_wide = spec.cwd.map(|p| to_wide(&p.to_string_lossy()));
    let failed = || GfmError::GitCmd { cmd: cmdline.clone(), kind: GitCmdError::SpawnFailed };

    unsafe {
        // ① 管道：仅子端可继承。stdin 接 NUL（不可写）。
        let mut sa_inherit = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: 1,
        };
        let mut stdout_read: HANDLE = ptr::null_mut();
        let mut stdout_write: HANDLE = ptr::null_mut();
        if CreatePipe(&mut stdout_read, &mut stdout_write, &sa_inherit, 0) == 0 {
            return Err(failed());
        }
        let mut stderr_read: HANDLE = ptr::null_mut();
        let mut stderr_write: HANDLE = ptr::null_mut();
        if CreatePipe(&mut stderr_read, &mut stderr_write, &sa_inherit, 0) == 0 {
            CloseHandle(stdout_read); CloseHandle(stdout_write);
            return Err(failed());
        }
        // 父端（read）不可继承；只让 write 端进入句柄白名单。
        SetHandleInformation(stdout_read, 1, 0);
        SetHandleInformation(stderr_read, 1, 0);
        let nul_path = to_wide("NUL");
        let stdin_child = CreateFileW(
            nul_path.as_ptr(), GENERIC_READ, FILE_SHARE_READ, &mut sa_inherit,
            OPEN_EXISTING, 0, ptr::null_mut(),
        );
        if stdin_child == INVALID_HANDLE_VALUE {
            CloseHandle(stdout_read); CloseHandle(stdout_write);
            CloseHandle(stderr_read); CloseHandle(stderr_write);
            return Err(failed());
        }

        // ② STARTUPINFOEXW + 句柄白名单（三个标准流子端）
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = stdin_child;
        si.StartupInfo.hStdOutput = stdout_write;
        si.StartupInfo.hStdError = stderr_write;
        let mut attr_size = 0usize;
        InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_size);
        let mut attr_buf = vec![0u8; attr_size];
        let attr_list = attr_buf.as_mut_ptr() as windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST;
        if InitializeProcThreadAttributeList(attr_list, 1, 0, &mut attr_size) == 0 {
            cleanup_all(stdin_child, stdout_read, stdout_write, stderr_read, stderr_write);
            return Err(failed());
        }
        let handles = [stdin_child, stdout_write, stderr_write];
        if UpdateProcThreadAttribute(
            attr_list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr() as *const core::ffi::c_void,
            std::mem::size_of_val(&handles), ptr::null_mut(), ptr::null(),
        ) == 0 {
            DeleteProcThreadAttributeList(attr_list);
            cleanup_all(stdin_child, stdout_read, stdout_write, stderr_read, stderr_write);
            return Err(failed());
        }
        si.lpAttributeList = attr_list;

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        let ok = CreateProcessW(
            exe_wide.as_ptr(), cmd_wide.as_mut_ptr(), ptr::null(), ptr::null(),
            1, flags, env_wide.as_ptr() as *const core::ffi::c_void,
            cwd_wide.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            &si.StartupInfo, &mut pi,
        );
        if ok == 0 {
            DeleteProcThreadAttributeList(attr_list);
            cleanup_all(stdin_child, stdout_read, stdout_write, stderr_read, stderr_write);
            return Err(failed());
        }
        let proc_guard = OwnedHandle(pi.hProcess);
        let thread_guard = OwnedHandle(pi.hThread);
        // ③ 关闭子端副本、释放属性列表；进程仍挂起。
        CloseHandle(stdin_child);
        CloseHandle(stdout_write);
        CloseHandle(stderr_write);
        DeleteProcThreadAttributeList(attr_list);

        // ④ Job Object + KILL_ON_JOB_CLOSE，然后分配（进程仍挂起）。
        let job = CreateJobObjectW(ptr::null(), ptr::null());
        if job.is_null() || job == INVALID_HANDLE_VALUE {
            TerminateProcess(proc_guard.0, 1);
            cleanup_parent_reads(stdout_read, stderr_read);
            return Err(GfmError::GitCmd { cmd: cmdline, kind: GitCmdError::JobAssignFailed });
        }
        // RAII：句柄在整个运行期保持打开；KILL_ON_JOB_CLOSE 依赖它存活。
        let _job_guard = OwnedHandle(job);
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(job, JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) == 0
            || AssignProcessToJobObject(job, proc_guard.0) == 0 {
            TerminateProcess(proc_guard.0, 1);
            let _ = WaitForSingleObject(proc_guard.0, 5000);
            cleanup_parent_reads(stdout_read, stderr_read);
            return Err(GfmError::GitCmd { cmd: cmdline, kind: GitCmdError::JobAssignFailed });
        }

        // ⑤ 恢复主线程：到这一步才真正开始运行。
        if ResumeThread(thread_guard.0) == u32::MAX {
            TerminateJobObject(job, 1);
            let _ = WaitForSingleObject(proc_guard.0, 5000);
            cleanup_parent_reads(stdout_read, stderr_read);
            return Err(GfmError::GitCmd { cmd: cmdline, kind: GitCmdError::JobAssignFailed });
        }
        drop(thread_guard);

        // ⑥ 有界读 + 等待；超时/取消 ⇒ TerminateJobObject 整树。
        let out_guard = OwnedHandle(stdout_read);
        let err_guard = OwnedHandle(stderr_read);
        let start = Instant::now();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut truncated = false;
        let mut timed_out = false;
        let mut cancelled = false;
        let mut killed = false;
        loop {
            let status = WaitForSingleObject(proc_guard.0, WAIT_POLL_MS);
            drain_pipe(out_guard.0, &mut stdout, spec.output_limit, &mut truncated);
            drain_pipe(err_guard.0, &mut stderr, spec.output_limit, &mut truncated);
            if spec.cancel.map_or(false, |c| c.load(std::sync::atomic::Ordering::SeqCst)) {
                cancelled = true;
                TerminateJobObject(job, 1); killed = true;
                let _ = WaitForSingleObject(proc_guard.0, 5000);
                break;
            }
            if status == WAIT_OBJECT_0 { break; }
            if status == WAIT_TIMEOUT && start.elapsed() >= spec.timeout {
                timed_out = true;
                TerminateJobObject(job, 1); killed = true;
                let _ = WaitForSingleObject(proc_guard.0, 5000);
                break;
            }
            if status != WAIT_TIMEOUT { break; } // WAIT_FAILED：按未知保守处理
        }
        drain_pipe(out_guard.0, &mut stdout, spec.output_limit, &mut truncated);
        drain_pipe(err_guard.0, &mut stderr, spec.output_limit, &mut truncated);
        let mut code = 0u32;
        let got_code = GetExitCodeProcess(proc_guard.0, &mut code) != 0;
        Ok(RunOutcome {
            code: if got_code { Some(code as i32) } else { None },
            stdout, stderr, truncated, timed_out, cancelled,
            killed_by_job: killed, elapsed: start.elapsed(),
        })
    }
}

fn drain_pipe(handle: HANDLE, out: &mut Vec<u8>, limit: usize, truncated: &mut bool) {
    let mut buf = [0u8; 8192];
    loop {
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(handle, buf.as_mut_ptr(), buf.len() as u32, &mut read, ptr::null_mut())
        };
        if ok == 0 || read == 0 { break; }
        let n = read as usize;
        if out.len() + n > limit {
            let remain = limit.saturating_sub(out.len());
            out.extend_from_slice(&buf[..remain]);
            *truncated = true;
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn cleanup_all(a: HANDLE, b: HANDLE, c: HANDLE, d: HANDLE, e: HANDLE) {
    for h in [a, b, c, d, e] {
        if !h.is_null() && h != INVALID_HANDLE_VALUE { unsafe { CloseHandle(h); } }
    }
}
fn cleanup_parent_reads(a: HANDLE, b: HANDLE) {
    if !a.is_null() { unsafe { CloseHandle(a); } }
    if !b.is_null() { unsafe { CloseHandle(b); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_quoting_follows_windows_rules() {
        assert_eq!(quote_arg(OsStr::new("plain")), "plain");
        assert_eq!(quote_arg(OsStr::new("a b")), "\"a b\"");
        assert_eq!(quote_arg(OsStr::new("a\"b")), "\"a\\\"b\"");
        assert_eq!(quote_arg(OsStr::new("C:\\path\\")), "C:\\path\\");
    }

    #[test]
    fn env_drops_redirect_variables_and_adds_prompt_guard() {
        let env = build_environment(&[]);
        let text = String::from_utf16_lossy(&env);
        assert!(text.contains("GIT_TERMINAL_PROMPT=0"));
        assert!(!text.contains("GIT_DIR="));
        assert!(!text.contains("GIT_WORK_TREE="));
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::path::PathBuf;

    /// 真实受管进程测试：用系统 git.exe 验证挂起创建→句柄白名单→Job→恢复的完整路径。
    /// 只读命令，不访问任何仓库或网络。
    #[test]
    fn managed_process_runs_real_git_version() {
        let git = PathBuf::from(r"C:\Program Files\Git\cmd\git.exe");
        if !git.is_file() { eprintln!("跳过：未找到系统 git.exe"); return; }
        let args = vec![OsString::from("--version")];
        let env: Vec<(OsString, OsString)> = Vec::new();
        let spec = RunSpec {
            exe: &git, args: &args, cwd: None, extra_env: &env,
            read_only: true, timeout: Duration::from_secs(15), cancel: None, output_limit: 4096,
        };
        let out = run_managed(&spec).expect("受管进程启动失败");
        assert_eq!(out.code, Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("git version"), "stdout={text}");
        assert!(!out.timed_out && !out.truncated && !out.killed_by_job);
    }
}
