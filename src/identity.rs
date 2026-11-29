//! 仓库身份：Win32 卷序列号 + FileIdInfo（强 RepoKey）与 Git common-dir 验证。
//! 短时占用快照/OID CAS 不是检出排他证据；本模块只证明身份，不证明排他。

use crate::error::{GfmError, Result};
use crate::git::GitRunner;
use crate::process;
use crate::process::{RunSpec, STD_TIMEOUT_LOCAL};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileInformationByHandleEx, OPEN_EXISTING, FileIdInfo, FILE_ID_INFO,
};

/// 强身份：卷序列号 + 128bit File ID（hex）+ common-dir 规范化路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIdentity {
    pub volume_serial: String,
    pub file_id_hex: String,
    pub common_dir_display: String,
    pub common_dir_key: String,
    pub is_bare: bool,
}

impl RepoIdentity {
    pub fn repo_key(&self) -> String {
        format!("{}:{}", self.volume_serial, self.file_id_hex)
    }
    pub fn is_strong(&self) -> bool {
        !self.volume_serial.is_empty() && self.file_id_hex.len() == 32
    }
}

/// 用 Win32 句柄读取文件身份；native_io_path 为加 \\?\ 前缀的本地路径。
pub fn file_identity(native_io_path: &str) -> Result<(String, String)> {
    let wide: Vec<u16> = native_io_path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle: HANDLE = CreateFileW(
            wide.as_ptr(), GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS, std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(GfmError::Identity("无法打开文件以读取身份".into()));
        }
        // 优先 FileIdInfo（128bit），回退 BY_HANDLE_FILE_INFORMATION。
        let mut id_info: FILE_ID_INFO = std::mem::zeroed();
        let ok = GetFileInformationByHandleEx(
            handle, FileIdInfo, &mut id_info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        );
        let (volume, file_id) = if ok != 0 {
            let volume = format!("{:08X}", id_info.VolumeSerialNumber);
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&id_info.FileId.Identifier);
            let file_id = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
            (volume, file_id)
        } else {
            CloseHandle(handle);
            return Err(GfmError::Identity("无法读取 FileIdInfo".into()));
        };
        CloseHandle(handle);
        if file_id.len() != 32 {
            return Err(GfmError::Identity("File ID 长度异常".into()));
        }
        Ok((volume, file_id))
    }
}

/// 把普通路径转成 Win32 \\?\ 前缀（仅文件 API 使用，不传给 git）。
pub fn to_native_io_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.starts_with("\\\\?\\") { return s.into_owned(); }
    if s.starts_with("\\\\") { return format!("\\\\?\\UNC\\{}", &s[2..]); }
    format!("\\\\?\\{s}")
}

/// 用只读 Git 命令解析 common-dir、toplevel 与裸库标记，避免继承父库。
pub fn resolve_identity(git: &GitRunner, candidate: &Path) -> Result<RepoIdentity> {
    if !candidate.is_dir() {
        return Err(GfmError::Identity("候选路径不是目录".into()));
    }
    let args: Vec<OsString> = ["rev-parse", "--absolute-git-dir", "--git-common-dir", "--is-bare-repository"]
        .iter().map(OsString::from).collect();
    let spec_args = {
        let mut a = vec![OsString::from("--no-optional-locks"), OsString::from("-c"), OsString::from("core.quotepath=false")];
        a.extend(args.clone());
        a
    };
    let env: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &git.exe, args: &spec_args, cwd: Some(candidate), extra_env: &env,
        read_only: true, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 64 * 1024,
    };
    let out = process::run_managed(&spec)?;
    if out.code != Some(0) || out.timed_out || out.truncated {
        return Err(GfmError::Identity("仓库身份解析命令失败".into()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 3 {
        return Err(GfmError::Identity("身份解析输出字段不足".into()));
    }
    let git_dir = PathBuf::from(lines[0].trim());
    let mut common_dir = PathBuf::from(lines[1].trim());
    let is_bare = lines[2].trim() == "true";
    // --git-common-dir 可能返回相对路径（主 worktree 下为 ".git"）；以候选目录为基解析。
    if common_dir.is_relative() {
        common_dir = candidate.join(common_dir);
    }
    // 验证解析到的 common-dir 确实位于候选内（防止继承父库）。
    let canonical_common = common_dir.canonicalize().map_err(|_| GfmError::Identity("common-dir 不可解析".into()))?;
    if !canonical_common.starts_with(candidate.canonicalize().map_err(|_| GfmError::Identity("候选不可解析".into()))?) {
        return Err(GfmError::Identity("解析到的仓库不是候选本身（可能继承父库）".into()));
    }
    let (volume, file_id) = file_identity(&to_native_io_path(&canonical_common))?;
    let display = canonical_common.to_string_lossy().into_owned();
    let key = canonical_common.to_string_lossy().to_lowercase().replace('/', "\\");
    let _ = git_dir;
    Ok(RepoIdentity {
        volume_serial: volume, file_id_hex: file_id,
        common_dir_display: display, common_dir_key: key, is_bare,
    })
}

/// 只读状态检查：严格干净判定（暂存/未暂存/未跟踪/子模块脏均拒绝）。
pub fn is_strict_clean(git: &GitRunner, worktree: &Path) -> Result<bool> {
    let args: Vec<OsString> = [
        "--no-optional-locks", "status", "--porcelain=v2", "-z",
        "--untracked-files=all", "--ignore-submodules=none",
    ].iter().map(OsString::from).collect();
    let env: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &git.exe, args: &args, cwd: Some(worktree), extra_env: &env,
        read_only: true, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 2 * 1024 * 1024,
    };
    let out = process::run_managed(&spec)?;
    if out.code != Some(0) || out.timed_out || out.truncated {
        return Ok(false); // 无法确认即拒绝
    }
    Ok(out.stdout.iter().all(|b| *b == 0))
}

/// 占用盘点：目标 ref 是否在任一 Worktree 检出。已知干净检出只阻断本地写入，
/// 不阻断隔离准备或经门禁的远端写入。
pub fn worktree_occupancy(git: &GitRunner, repo: &Path, full_ref: &str) -> Result<Vec<PathBuf>> {
    let branch = full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref);
    let args: Vec<OsString> = ["--no-optional-locks", "worktree", "list", "--porcelain"]
        .iter().map(OsString::from).collect();
    let env: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &git.exe, args: &args, cwd: Some(repo), extra_env: &env,
        read_only: true, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 2 * 1024 * 1024,
    };
    let out = process::run_managed(&spec)?;
    if out.code != Some(0) || out.truncated || out.timed_out {
        return Err(GfmError::Identity("Worktree 盘点失败；占用未知，硬阻断".into()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut occupied = Vec::new();
    let mut current = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if let Some(br) = line.strip_prefix("branch ") {
            if br == full_ref || br == format!("refs/heads/{branch}") {
                if let Some(p) = current.take() { occupied.push(p); }
            }
        }
    }
    Ok(occupied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_is_strong_only_with_both_identifiers() {
        let id = RepoIdentity {
            volume_serial: "1234ABCD".into(), file_id_hex: "a".repeat(32),
            common_dir_display: "D:/p/.git".into(), common_dir_key: "d:\\p\\.git".into(), is_bare: false,
        };
        assert!(id.is_strong());
        assert!(id.repo_key().contains("1234ABCD"));
        let weak = RepoIdentity { volume_serial: "".into(), ..id };
        assert!(!weak.is_strong());
    }

    #[test]
    fn native_path_prefix_handles_local_and_unc() {
        assert!(to_native_io_path(Path::new("D:\\repo")).starts_with("\\\\?\\D:\\"));
        assert!(to_native_io_path(Path::new("\\\\server\\share")).starts_with("\\\\?\\UNC\\"));
    }
}
