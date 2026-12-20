//! Git 环境探测与命令构造。
//! 版本只给出能力上界；实际能力必须由夹具/门禁证据启用，默认全部关闭。
//! 参数一律数组直传，白名单之外的子命令拒绝执行。

use crate::error::{GfmError, GitCmdError, Result};
use crate::model::GitCapabilities;
use crate::process::{self, RunOutcome, RunSpec, STD_TIMEOUT_LOCAL, STD_TIMEOUT_LSREMOTE};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// 只读子命令白名单（《03》§1.3）。写命令由事务层显式放行，不在此默认集合内。
pub const READ_ONLY_COMMANDS: &[&str] = &[
    "rev-parse", "status", "symbolic-ref", "for-each-ref", "show-ref", "rev-list",
    "merge-base", "ls-remote", "branch", "config", "worktree", "log", "cat-file",
];

/// 精确命令白名单：写命令必须逐个显式匹配，禁止模糊放行。
pub fn command_allowed(sub: &str, read_only: bool) -> bool {
    if READ_ONLY_COMMANDS.contains(&sub) { return true; }
    if !read_only {
        matches!(sub, "fetch" | "push" | "merge" | "merge-tree" | "commit-tree" | "update-ref")
    } else {
        false
    }
}

/// Find the Git subcommand after supported global options. Values of `-c`, `-C`,
/// or `--git-dir` are arguments, never subcommands. Reject unknown global options
/// instead of accidentally authorizing a later positional argument.
fn subcommand(args: &[OsString]) -> Option<&str> {
    let mut cursor = 0;
    while let Some(argument) = args.get(cursor)?.to_str() {
        if !argument.starts_with('-') {
            return Some(argument);
        }
        if matches!(argument, "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env") {
            if args.get(cursor + 1)?.is_empty() { return None; }
            cursor += 2;
        } else if matches!(argument, "--no-optional-locks" | "--no-pager" | "--literal-pathspecs" | "--no-replace-objects")
            || ["--git-dir=", "--work-tree=", "--namespace=", "--config-env="].iter().any(|p| argument.starts_with(p))
            || (argument.starts_with("-c") && argument.len() > 2)
        {
            cursor += 1;
        } else {
            return None;
        }
    }
    None
}

/// 能力探测结果：每一项都来自对应用内临时夹具仓库的真实执行，不是版本推断。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProbeResult {
    pub porcelain_v2: bool,
    pub worktree_z: bool,
    pub fast_merge: bool, // merge-tree --write-tree -z 全链路夹具通过
    pub merge_commit_tree: bool,
}

/// 探测证据缓存（存 settings.probe_cache）：记录产生证据时的 git 安装身份
/// （路径、二进制 size+mtime 指纹、版本）与能力位。证据只取决于这份安装本身，
/// 与用户仓库/时间无关，可跨启动复用；复核时三项身份任一变化即作废重探。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProbeCache {
    pub exe_path: String,
    pub exe_size: u64,
    pub exe_mtime: i64,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub porcelain_v2: bool,
    pub worktree_z: bool,
    pub fast_merge: bool,
    pub merge_commit_tree: bool,
    pub probed_at: i64,
}

impl ProbeCache {
    fn from_probe(exe: &Path, caps: &GitCapabilities, probe: ProbeResult) -> Self {
        let (exe_size, exe_mtime) = exe_fingerprint(exe).unwrap_or((0, 0));
        Self {
            exe_path: exe.to_string_lossy().into_owned(),
            exe_size,
            exe_mtime,
            major: caps.major,
            minor: caps.minor,
            patch: caps.patch,
            porcelain_v2: probe.porcelain_v2,
            worktree_z: probe.worktree_z,
            fast_merge: probe.fast_merge,
            merge_commit_tree: probe.merge_commit_tree,
            probed_at: crate::db::now_secs(),
        }
    }

    fn probe_result(&self) -> ProbeResult {
        ProbeResult {
            porcelain_v2: self.porcelain_v2,
            worktree_z: self.worktree_z,
            fast_merge: self.fast_merge,
            merge_commit_tree: self.merge_commit_tree,
        }
    }

    /// 缓存身份复核：路径、二进制指纹、版本三者一致才允许复用证据。
    fn matches(&self, exe: &Path, major: u32, minor: u32, patch: u32) -> bool {
        self.exe_path == exe.to_string_lossy()
            && exe_fingerprint(exe) == Some((self.exe_size, self.exe_mtime))
            && (self.major, self.minor, self.patch) == (major, minor, patch)
    }
}

/// git.exe 的稳定指纹：size + mtime（秒）。升级/重装 git 必然改变其一。
fn exe_fingerprint(exe: &Path) -> Option<(u64, i64)> {
    let md = std::fs::metadata(exe).ok()?;
    let mtime = md.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some((md.len(), mtime))
}

/// 在应用自有临时目录内做只读+plumbing 探测；绝不触碰用户仓库。
/// 复用调用方已解析版本的 runner，不重复起 `git --version`。
/// 返回的能力位随后写入 GitRunner，合并路径按位放行。
pub fn probe_capabilities(runner: &GitRunner) -> ProbeResult {
    let result = ProbeResult::default();
    let Ok(temp) = std::env::temp_dir().canonicalize() else { return result };
    let dir = temp.join(format!("gfm-probe-{}-{}", std::process::id(), now_nanos()));
    if std::fs::create_dir_all(&dir).is_err() { return result; }
    let guard = TempDirGuard(dir.clone());
    let caps = probe_in(runner, &dir);
    drop(guard);
    caps
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0)
}

fn probe_in(runner: &GitRunner, dir: &Path) -> ProbeResult {
    let mut result = ProbeResult::default();
    let env = vec![
        (OsString::from("GIT_AUTHOR_NAME"), OsString::from("GitFlow Manager")),
        (OsString::from("GIT_AUTHOR_EMAIL"), OsString::from("gfm@localhost")),
        (OsString::from("GIT_COMMITTER_NAME"), OsString::from("GitFlow Manager")),
        (OsString::from("GIT_COMMITTER_EMAIL"), OsString::from("gfm@localhost")),
    ];
    // 每个 fixture 命令统一附 -c core.autocrlf=false（等价于原独立的 config 调用，
    // 少起一个 git 进程）；文本转换关闭，避免 autocrlf 影响探测结论。
    let run = |args: &[&str], cwd: Option<&Path>, timeout: Duration| -> Option<RunOutcome> {
        let mut argv: Vec<OsString> = ["-c", "core.autocrlf=false"].iter().map(OsString::from).collect();
        argv.extend(args.iter().map(OsString::from));
        let spec = RunSpec {
            exe: &runner.exe, args: &argv, cwd, extra_env: &env,
            read_only: false, timeout, cancel: None, output_limit: 1024 * 1024,
        };
        process::run_managed(&spec).ok()
    };
    // ① init + 两条独立提交（夹具仓库，应用自有；先写文件再入库，无 stdin 依赖）。
    let ok_init = run(&["init", "-b", "main", "--quiet"], Some(dir), STD_TIMEOUT_LOCAL)
        .map(|o| o.code == Some(0)).unwrap_or(false);
    if !ok_init { return result; }
    let f = dir.join("probe.txt");
    if std::fs::write(&f, "probe\n").is_err() { return result; }
    let ok_blob = run(&["add", "probe.txt"], Some(dir), STD_TIMEOUT_LOCAL).map(|o| o.code == Some(0)).unwrap_or(false)
        && run(&["commit", "-m", "probe base", "--quiet"], Some(dir), STD_TIMEOUT_LOCAL).map(|o| o.code == Some(0)).unwrap_or(false);
    if !ok_blob { return result; }
    let head = match run(&["rev-parse", "HEAD"], Some(dir), STD_TIMEOUT_LOCAL) {
        Some(o) if o.code == Some(0) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return result,
    };
    if head.len() != 40 { return result; }
    // 分叉第二条提交（tree 与基不同）。
    let f2 = dir.join("probe2.txt");
    if std::fs::write(&f2, "second\n").is_err() { return result; }
    let ok2 = run(&["add", "probe2.txt"], Some(dir), STD_TIMEOUT_LOCAL).map(|o| o.code == Some(0)).unwrap_or(false)
        && run(&["commit", "-m", "probe other", "--quiet"], Some(dir), STD_TIMEOUT_LOCAL).map(|o| o.code == Some(0)).unwrap_or(false);
    if !ok2 { return result; }
    let other = match run(&["rev-parse", "HEAD"], Some(dir), STD_TIMEOUT_LOCAL) {
        Some(o) if o.code == Some(0) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => return result,
    };
    // ② porcelain v2 / worktree -z 只读探测。
    result.porcelain_v2 = run(&["status", "--porcelain=v2", "-z"], Some(dir), STD_TIMEOUT_LOCAL)
        .map(|o| o.code == Some(0) && o.stdout.iter().all(|b| *b == 0)).unwrap_or(false);
    result.worktree_z = run(&["worktree", "list", "--porcelain", "-z"], Some(dir), STD_TIMEOUT_LOCAL)
        .map(|o| o.code == Some(0) && !o.stdout.is_empty()).unwrap_or(false);
    // ③ merge-tree 快速档探测（干净真合并 + 解析）。
    let args: Vec<OsString> = base_args(false).into_iter().chain([
        OsString::from("merge-tree"), OsString::from("--write-tree"),
        OsString::from("-z"), OsString::from("--no-messages"),
        OsString::from(&head), OsString::from(&other),
    ].into_iter()).collect();
    let env2: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &runner.exe, args: &args, cwd: Some(dir), extra_env: &env2,
        read_only: false, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 64 * 1024,
    };
    if let Ok(out) = process::run_managed(&spec) {
        if out.code == Some(0) && !out.truncated {
            if let Some(tree) = out.stdout.split(|b| *b == 0).next() {
                let tree = String::from_utf8_lossy(tree).trim().to_string();
                if tree.len() == 40 && tree.bytes().all(|b| b.is_ascii_hexdigit()) {
                    result.fast_merge = true;
                    // commit-tree 探测：结果对象可创建。
                    let ct_args: Vec<OsString> = base_args(false).into_iter().chain([
                        OsString::from("commit-tree"), OsString::from(tree),
                        OsString::from("-p"), OsString::from(&head),
                        OsString::from("-p"), OsString::from(&other),
                        OsString::from("-m"), OsString::from("probe merge"),
                    ].into_iter()).collect();
                    let env3 = env.clone();
                    let spec = RunSpec {
                        exe: &runner.exe, args: &ct_args, cwd: Some(dir), extra_env: &env3,
                        read_only: false, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 4096,
                    };
                    result.merge_commit_tree = process::run_managed(&spec)
                        .map(|o| o.code == Some(0)).unwrap_or(false);
                }
            }
        }
    }
    result
}

/// 探测定位 git.exe：用户指定 → PATH → 常见安装目录 → 卸载注册表项（此处覆盖前三者）。
pub fn locate_git(user_path: &str) -> Result<PathBuf> {
    if !user_path.trim().is_empty() {
        let p = PathBuf::from(user_path);
        if p.is_file() { return Ok(p); }
        return Err(GfmError::GitEnv(format!("指定的 git 路径不存在: {user_path}")));
    }
    if let Some(found) = search_path("git.exe") { return Ok(found); }
    for candidate in [
        "C:/Program Files/Git/cmd/git.exe",
        "C:/Program Files/Git/bin/git.exe",
        "C:/Program Files (x86)/Git/cmd/git.exe",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_file() { return Ok(p); }
    }
    Err(GfmError::GitEnv("未找到 git.exe；请在设置中指定路径".into()))
}

fn search_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() { return Some(candidate); }
    }
    None
}

/// 基础前缀：只读命令追加 --no-optional-locks；统一 -c 收敛配置。
pub fn base_args(read_only: bool) -> Vec<OsString> {
    let mut args = Vec::new();
    if read_only { args.push(OsString::from("--no-optional-locks")); }
    args.push(OsString::from("-c"));
    args.push(OsString::from("core.quotepath=false"));
    args.push(OsString::from("-c"));
    args.push(OsString::from("i18n.logOutputEncoding=UTF-8"));
    args.push(OsString::from("-c"));
    args.push(OsString::from("core.longpaths=true"));
    args
}

pub struct GitRunner {
    pub exe: PathBuf,
    pub capabilities: GitCapabilities,
}

impl GitRunner {
    /// 仅解析版本（无夹具探测）；probe_capabilities 内部复用。
    pub fn detect_version_only(exe: &Path) -> Result<Self> {
        let args = {
            let mut a = base_args(true);
            a.push(OsString::from("--version"));
            a
        };
        let env: Vec<(OsString, OsString)> = Vec::new();
        let spec = RunSpec {
            exe, args: &args, cwd: None, extra_env: &env,
            read_only: true, timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 64 * 1024,
        };
        let out = process::run_managed(&spec)?;
        if out.code != Some(0) || out.timed_out || out.truncated {
            return Err(GfmError::GitCmd { cmd: "git --version".into(), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (major, minor, patch) = parse_version(&text)?;
        let read_baseline = major > 2 || (major == 2 && minor >= 25);
        if !read_baseline {
            return Err(GfmError::GitEnv(format!("Git {major}.{minor}.{patch} 低于只读基线 2.25")));
        }
        Ok(Self { exe: exe.to_path_buf(), capabilities: GitCapabilities {
            major, minor, patch,
            read_baseline,
            // 版本与夹具证据未核验前，一切写/合并能力保持关闭。
            classic: false, fast: false, porcelain_v2: false, worktree_z: false, remote_gate: false,
        } })
    }

    /// 探测版本并生成能力快照：版本给上界，写/合并能力位由**应用内临时夹具真实执行**启用。
    /// classic（经典 Worktree 引擎）与 remote_gate（服务端旧值证据）在本版本交付中保持关闭。
    /// 每次全量探测（测试与首次启动路径）；日常启动请走 `detect_with_cache`。
    pub fn detect(exe: PathBuf) -> Result<Self> {
        Self::detect_with_cache(&exe, None).map(|(r, _)| r)
    }

    /// 缓存感知检测：只跑一次 `git --version` 复核。
    /// 探测结果只取决于这份 git 安装（路径+版本+二进制指纹），与用户仓库/时间无关；
    /// 缓存命中（路径、文件指纹、版本三者一致）直接复用夹具证据，跳过 12 次夹具进程；
    /// 任一不一致（git 升级/更换/路径改变）即全量重探并返回新缓存。
    /// fail-closed 语义不变：缓存的是已取得的执行证据，复核确认证据仍适用于同一二进制。
    pub fn detect_with_cache(exe: &Path, cache: Option<&ProbeCache>) -> Result<(Self, ProbeCache)> {
        let runner = Self::detect_version_only(exe)?;
        let caps = runner.capabilities;
        let fresh = if let Some(c) = cache.filter(|c| c.matches(exe, caps.major, caps.minor, caps.patch)) {
            c.clone()
        } else {
            let probe = probe_capabilities(&runner);
            ProbeCache::from_probe(exe, &caps, probe)
        };
        Ok((Self::finish_with_probe(runner, &fresh.probe_result()), fresh))
    }

    /// 把夹具证据按既有规则写入能力位（fast 仍受版本上界约束）。
    fn finish_with_probe(mut runner: Self, probe: &ProbeResult) -> Self {
        let version_ok_fast =
            runner.capabilities.major > 2 || (runner.capabilities.major == 2 && runner.capabilities.minor >= 38);
        runner.capabilities.porcelain_v2 = probe.porcelain_v2;
        runner.capabilities.worktree_z = probe.worktree_z;
        runner.capabilities.fast = version_ok_fast && probe.fast_merge && probe.merge_commit_tree;
        runner
    }

    /// 执行一次受管命令；先做白名单校验。cwd 必须是调用方已核验的路径。
    pub fn run(
        &self,
        args: &[OsString],
        cwd: Option<&Path>,
        read_only: bool,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<RunOutcome> {
        let sub = subcommand(args).unwrap_or_default();
        if sub.is_empty() || !command_allowed(sub, read_only) {
            return Err(GfmError::GitEnv(format!("子命令未获白名单放行: {sub}")));
        }
        let mut full = base_args(read_only);
        full.extend_from_slice(args);
        let env: Vec<(OsString, OsString)> = Vec::new();
        let spec = RunSpec {
            exe: &self.exe, args: &full, cwd, extra_env: &env,
            read_only, timeout, cancel, output_limit: 2 * 1024 * 1024,
        };
        process::run_managed(&spec)
    }

    /// ls-remote 只读复核：返回解冻端点上完整 ref 的 OID（必须恰好一条）。
    pub fn ls_remote_one(&self, endpoint: &str, full_ref: &str, cwd: Option<&Path>) -> Result<Option<String>> {
        let args: Vec<OsString> = [
            "--no-optional-locks", "ls-remote", "--exit-code", "--refs", "--",
            endpoint, full_ref,
        ].iter().map(OsString::from).collect();
        let out = self.run(&args, cwd, true, STD_TIMEOUT_LSREMOTE, None)?;
        if out.code == Some(2) { return Ok(None); } // --exit-code：无匹配
        if out.code != Some(0) || out.truncated || out.timed_out {
            return Err(GfmError::GitCmd { cmd: format!("ls-remote {full_ref}"), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut found: Option<String> = None;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let oid = parts.next().unwrap_or("");
            let rf = parts.next().unwrap_or("");
            if parts.next().is_some() || rf != full_ref || !is_oid(oid) {
                return Err(GfmError::GitEnv("ls-remote 输出格式异常或重复匹配".into()));
            }
            if found.replace(oid.to_string()).is_some() {
                return Err(GfmError::GitEnv("ls-remote 返回重复记录".into()));
            }
        }
        Ok(found)
    }
}

/// 解析 `git version X.Y.Z.windows.N` 前三个数字段。
pub fn parse_version(text: &str) -> Result<(u32, u32, u32)> {
    let text = text.trim();
    let rest = text.strip_prefix("git version ").ok_or_else(|| GfmError::GitEnv(format!("无法解析 git 版本: {text}")))?;
    let numbers: Vec<&str> = rest.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).collect();
    if numbers.len() < 3 {
        return Err(GfmError::GitEnv(format!("git 版本字段不足: {text}")));
    }
    Ok((numbers[0].parse().unwrap_or(0), numbers[1].parse().unwrap_or(0), numbers[2].parse().unwrap_or(0)))
}

/// OID 格式校验：40 位十六进制（v1 只接受 SHA-1）。
pub fn is_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 完整 ref 校验：必须在 refs/heads/ 下，且无禁止字符。
pub fn is_full_branch_ref(s: &str) -> bool {
    if let Some(name) = s.strip_prefix("refs/heads/") {
        !name.is_empty()
            && !name.starts_with('-')
            && !name.starts_with('/')
            && !name.ends_with('/')
            && !name.ends_with('.')
            && name != "@"
            && !name.contains("@{")
            && !name.chars().any(|c| c.is_control() || c.is_whitespace())
            && name.split('/').all(|part| !part.starts_with('.') && !part.ends_with(".lock"))
            && !name.contains("..")
            && !name.contains("//")
            && !name.contains(' ')
            && !name.contains('~')
            && !name.contains('^')
            && !name.contains(':')
            && !name.contains('?')
            && !name.contains('*')
            && !name.contains('[')
            && !name.contains('\\')
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parser_handles_windows_suffix() {
        assert_eq!(parse_version("git version 2.45.1.windows.1\n").unwrap(), (2, 45, 1));
        assert_eq!(parse_version("git version 2.25.0").unwrap(), (2, 25, 0));
        assert!(parse_version("nonsense").is_err());
    }

    #[test]
    fn whitelist_rejects_shell_style_and_writes_in_read_only() {
        assert!(command_allowed("rev-parse", true));
        assert!(!command_allowed("push", true));
        assert!(!command_allowed("cmd", false));
        assert!(command_allowed("fetch", false));
    }

    #[test]
    fn finds_subcommand_after_global_option_values() {
        let argv = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(subcommand(&argv(&["-c", "push.followTags=false", "-c", "remote.origin.mirror=false", "push", "--porcelain"])), Some("push"));
        assert_eq!(subcommand(&argv(&["--no-optional-locks", "--git-dir", "D:\\a repo\\.git", "show-ref"])), Some("show-ref"));
        assert_eq!(subcommand(&argv(&["-cfoo=bar", "--work-tree=D:\\a repo", "status"])), Some("status"));
        assert_eq!(subcommand(&argv(&["-c"])), None);
        assert_eq!(subcommand(&argv(&["--unknown-global", "status"])), None);
    }

    #[test]
    fn oid_and_full_ref_validation() {
        assert!(is_oid(&"a".repeat(40)));
        assert!(!is_oid("abc"));
        assert!(is_full_branch_ref("refs/heads/feature/x"));
        assert!(!is_full_branch_ref("master"));
        assert!(!is_full_branch_ref("refs/heads/..bad"));
        assert!(!is_full_branch_ref("refs/heads/bad name"));
        for invalid in ["refs/heads/.hidden", "refs/heads/topic.lock", "refs/heads/a/.b", "refs/heads/a@{b", "refs/heads/topic.", "refs/heads/-option", "refs/heads/a\tb", "refs/heads/a\nb"] {
            assert!(!is_full_branch_ref(invalid), "accepted {invalid:?}");
        }
    }
}
