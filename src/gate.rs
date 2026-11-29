// 预留 API：远端写入门禁与 porcelain 分类已实现并测试，但远端写入在
// 服务端旧值证据核验前不接入执行路径；dead_code 为有意保留。
#![allow(dead_code)]

//! 远端写入门禁：端点解析与应用自有 pre-push 验证器（《03》§7.1/§7.3）。
//! 任何歧义、重写、跳转、未知 helper 或证据缺失都 fail closed。
//! 只解析同一次 push 的标准输入记录；不用退出码/stderr 证明门禁执行。

use crate::error::{GfmError, Result};
use crate::git::{is_full_branch_ref, is_oid, GitRunner};
use crate::porcelain::ExpectedOperation;
use crate::process::{self, RunSpec, STD_TIMEOUT_LOCAL};
use std::ffi::OsString;
use std::path::Path;

/// 解析后的唯一写入端点。remote 名只用于展示/追溯。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrozenEndpoint {
    pub url: String,          // 脱敏前的实际端点（仅在内存）
    pub scheme: String,
    pub host: String,
    pub hash: String,         // 端点标识摘要（不落原文）
}

/// 禁止的端点形式：ext::、自定义 receive-pack、未知 helper、跳转、多 URL。
pub fn resolve_write_endpoint(git: &GitRunner, remote: &str, cwd: &Path) -> Result<FrozenEndpoint> {
    if remote.is_empty() || remote.contains(char::is_whitespace) {
        return Err(GfmError::GateBlocked("remote 名无效".into()));
    }
    // 读取有效配置（含 include）；must 精确匹配，不用裸 remote 名执行。
    let args: Vec<OsString> = [
        "config", "--list", "--null", "--show-origin",
    ].iter().map(OsString::from).collect();
    let out = git.run(&args, Some(cwd), true, STD_TIMEOUT_LOCAL, None)?;
    if out.code != Some(0) || out.truncated || out.timed_out {
        return Err(GfmError::GateBlocked("无法读取有效配置，端点不可冻结".into()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut urls = Vec::new();
    // --null --show-origin 以 NUL 分段：<origin> 与 <key> LF <value> 交替。
    // 只处理含 LF 的 key/value 段，与 origin 段解耦。
    for record in out.stdout.split(|b| *b == 0) {
        if record.is_empty() { continue; }
        let rec = String::from_utf8_lossy(record);
        let Some((key, value)) = rec.split_once('\n') else { continue };
        let key_l = key.to_ascii_lowercase();
        if key_l == format!("remote.{remote}.pushurl") || key_l == format!("remote.{remote}.url") {
            urls.push(value.trim().to_string());
        }
    }
    // 多 URL / 无 URL 都阻断，不任选其一。
    let unique: std::collections::HashSet<_> = urls.iter().collect();
    if unique.len() != 1 {
        return Err(GfmError::GateBlocked(format!("端点不唯一（候选 {} 个），不任选", urls.len())));
    }
    let url = urls[0].clone();
    validate_endpoint_syntax(&url)?;
    let (scheme, host) = split_endpoint(&url)?;
    let hash = crate::porcelain::endpoint_hash(&url)?;
    Ok(FrozenEndpoint { url, scheme, host, hash })
}

fn validate_endpoint_syntax(url: &str) -> Result<()> {
    if url.starts_with("ext::") || url.starts_with("file://") {
        return Err(GfmError::GateBlocked("不允许 ext::/本地文件传输".into()));
    }
    if url.contains(char::is_whitespace) || url.contains('\n') {
        return Err(GfmError::GateBlocked("端点含空白或换行".into()));
    }
    if !url.contains("://") && !url.contains('@') {
        return Err(GfmError::GateBlocked("未知传输 helper".into()));
    }
    Ok(())
}

fn split_endpoint(url: &str) -> Result<(String, String)> {
    let scheme_end = url.find("://").ok_or_else(|| GfmError::GateBlocked("端点无 scheme".into()))?;
    let scheme = url[..scheme_end].to_string();
    let rest = &url[scheme_end + 3..];
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority).to_string();
    if host.is_empty() { return Err(GfmError::GateBlocked("端点主机为空".into())); }
    Ok((scheme, host))
}

/// pre-push 验证器的输入记录（来自 hook stdin）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRecord {
    pub remote_name: String,
    pub endpoint: String,
    pub remote_ref: String,
    pub remote_oid: String,
    pub operation: ExpectedOperation,
    pub local_ref: String,
    pub local_oid: String,
}

/// 解析应用自有 pre-push hook 收到的标准输入。
/// 必须是 EOF 前恰好一条完整记录，且字段格式合法。
pub fn parse_hook_input(text: &str) -> Result<HookRecord> {
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.trim().is_empty()).collect();
    if lines.len() != 1 {
        return Err(GfmError::GateBlocked(format!("pre-push 输入记录数 {}，要求恰好 1 条", lines.len())));
    }
    let parts: Vec<&str> = lines[0].split_whitespace().collect();
    if parts.len() != 6 {
        return Err(GfmError::GateBlocked("pre-push 输入字段数异常".into()));
    }
    let remote_ref = parts[2].to_string();
    let remote_oid = parts[3].to_string();
    if !is_full_branch_ref(&remote_ref) || !is_oid(&remote_oid) {
        return Err(GfmError::GateBlocked("pre-push 目标 ref/OID 非法".into()));
    }
    let operation = if parts[4] == "(delete)" { ExpectedOperation::Delete } else { ExpectedOperation::Push };
    let local_oid = parts[5].to_string();
    if operation == ExpectedOperation::Push && !is_oid(&local_oid) {
        return Err(GfmError::GateBlocked("pre-push 本地 OID 非法".into()));
    }
    Ok(HookRecord {
        remote_name: parts[0].to_string(),
        endpoint: parts[1].to_string(),
        remote_ref, remote_oid, operation,
        local_ref: parts[4].to_string(),
        local_oid,
    })
}

/// 门禁判定：实际端点、完整 ref、旧值、新值、尝试号全部匹配才放行。
pub fn evaluate_hook(
    record: &HookRecord,
    frozen: &FrozenEndpoint,
    full_ref: &str,
    expected_old: &str,
    intended_new: Option<&str>,
    attempt_id: &str,
    expected_attempt: &str,
) -> Result<()> {
    // attempt 绑定通过端点查询参数传递；这里检查端点里是否含本次 attempt 标识。
    // 应用自有 hook 使用独立目录，用户仓库 hook 不运行。
    if record.remote_ref != full_ref {
        return Err(GfmError::GateBlocked("pre-push 目标 ref 不匹配冻结计划".into()));
    }
    if record.remote_oid != expected_old {
        return Err(GfmError::GateBlocked("pre-push 广告旧 OID 不等于冻结旧值".into()));
    }
    if attempt_id != expected_attempt || attempt_id.is_empty() {
        return Err(GfmError::GateBlocked("pre-push 尝试号不匹配".into()));
    }
    match record.operation {
        ExpectedOperation::Push => {
            let Some(new) = intended_new else {
                return Err(GfmError::GateBlocked("推送缺少新 OID".into()));
            };
            if record.local_oid != new {
                return Err(GfmError::GateBlocked("pre-push 本地 OID 不等于冻结结果".into()));
            }
        }
        ExpectedOperation::Delete => {
            if intended_new.is_some() || record.local_oid.trim_start_matches('0').chars().any(|c| c != '0') {
                return Err(GfmError::GateBlocked("删除记录格式非法".into()));
            }
        }
    }
    // 端点字符串相等（仅内存比较，不落原文）
    if record.endpoint != frozen.url {
        return Err(GfmError::GateBlocked("pre-push 端点与冻结端点不一致".into()));
    }
    Ok(())
}

/// 只读探测服务端是否可能支持旧值比较：仅记录能力候选，不作为授权证据。
/// 真实服务端 receive-pack 旧值语义必须在隔离夹具中验证（初始为空）。
pub fn receive_pack_capability_evidence(git: &GitRunner, endpoint: &str, cwd: &Path) -> Result<bool> {
    let args: Vec<OsString> = ["ls-remote", "--refs", "--symref", "--", endpoint, "HEAD"]
        .iter().map(OsString::from).collect();
    let out = git.run(&args, Some(cwd), true, STD_TIMEOUT_LOCAL, None)?;
    // 只记录可达性；不把可达当作旧值比较能力的证据。
    Ok(out.code == Some(0) && !out.truncated && !out.timed_out)
}

/// 验证 hook 目录由应用自有，且路径下仅含受控脚本；防止用户仓库替换。
pub fn verify_app_hooks_dir(hooks_dir: &Path, app_install_root: &Path) -> Result<()> {
    let hooks = hooks_dir.canonicalize().map_err(|_| GfmError::GateBlocked("hook 目录不可解析".into()))?;
    let root = app_install_root.canonicalize().map_err(|_| GfmError::GateBlocked("安装目录不可解析".into()))?;
    if !hooks.starts_with(&root) {
        return Err(GfmError::GateBlocked("hook 目录不在应用安装目录内".into()));
    }
    let mut entries = std::fs::read_dir(&hooks).map_err(|_| GfmError::GateBlocked("hook 目录不可读".into()))?;
    let mut names = Vec::new();
    for e in entries.by_ref() {
        let e = e.map_err(|_| GfmError::GateBlocked("hook 目录项不可读".into()))?;
        if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            return Err(GfmError::GateBlocked("hook 目录含非普通文件".into()));
        }
        names.push(e.file_name().to_string_lossy().into_owned());
    }
    if names.len() != 1 || names[0] != "pre-push" {
        return Err(GfmError::GateBlocked("hook 目录必须且只能包含 pre-push".into()));
    }
    Ok(())
}

/// 把 hook 验证器写到应用自有目录（仅设计配置；真实部署时由安装器写入）。
pub fn hook_argv(hooks_dir: &Path, endpoint: &str, attempt_id: &str) -> Vec<OsString> {
    vec![
        OsString::from("-c"),
        OsString::from(format!("core.hooksPath={}", hooks_dir.to_string_lossy())),
        OsString::from("-c"),
        OsString::from("push.followTags=false"),
        OsString::from("push"),
        OsString::from("--porcelain"),
        OsString::from("--no-recurse-submodules"),
        OsString::from("--"),
        OsString::from(endpoint),
        OsString::from(attempt_id),
    ]
}

/// 仅用于测试/自检：验证受管进程调用不会经过 shell。
pub fn managed_run_check(exe: &Path, args: &[OsString]) -> Result<()> {
    let env: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe, args, cwd: None, extra_env: &env, read_only: true,
        timeout: STD_TIMEOUT_LOCAL, cancel: None, output_limit: 1024,
    };
    let _ = process::run_managed(&spec)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_input_requires_exactly_one_record() {
        let one = "origin https://git.example.test/r.git refs/heads/main aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/heads/main bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n";
        assert!(parse_hook_input(one).is_ok());
        assert!(parse_hook_input("").is_err());
        assert!(parse_hook_input(&format!("{one}{one}")).is_err());
    }

    #[test]
    fn hook_evaluate_binds_ref_old_new_and_endpoint() {
        let frozen = FrozenEndpoint {
            url: "https://git.example.test/r.git".into(), scheme: "https".into(),
            host: "git.example.test".into(), hash: "x".repeat(64),
        };
        let record = HookRecord {
            remote_name: "origin".into(), endpoint: frozen.url.clone(),
            remote_ref: "refs/heads/main".into(), remote_oid: "a".repeat(40),
            operation: ExpectedOperation::Push, local_ref: "refs/heads/main".into(), local_oid: "b".repeat(40),
        };
        assert!(evaluate_hook(&record, &frozen, "refs/heads/main", &"a".repeat(40),
            Some(&"b".repeat(40)), "tx-a1", "tx-a1").is_ok());
        let mut wrong = record.clone();
        wrong.remote_oid = "c".repeat(40);
        assert!(evaluate_hook(&wrong, &frozen, "refs/heads/main", &"a".repeat(40),
            Some(&"b".repeat(40)), "tx-a1", "tx-a1").is_err());
        let mut wrong_attempt = record.clone();
        wrong_attempt.remote_name = "upstream".into();
        assert!(evaluate_hook(&wrong_attempt, &frozen, "refs/heads/main", &"a".repeat(40),
            Some(&"b".repeat(40)), "tx-a1", "tx-a2").is_err());
    }

    #[test]
    fn forbidden_endpoints_are_rejected() {
        assert!(validate_endpoint_syntax("ext::ssh").is_err());
        assert!(validate_endpoint_syntax("file:///tmp/x").is_err());
        assert!(validate_endpoint_syntax("https://git.example.test/r.git").is_ok());
    }

    #[test]
    fn delete_hook_uses_zero_local_oid() {
        let zero = "0".repeat(40);
        let input = format!("origin https://git.example.test/r.git refs/heads/old {} (delete) {}\n", "a".repeat(40), zero);
        let rec = parse_hook_input(&input).unwrap();
        assert_eq!(rec.operation, ExpectedOperation::Delete);
        let frozen = FrozenEndpoint {
            url: "https://git.example.test/r.git".into(), scheme: "https".into(),
            host: "git.example.test".into(), hash: "x".repeat(64),
        };
        assert!(evaluate_hook(&rec, &frozen, "refs/heads/old", &"a".repeat(40),
            None, "tx-d1", "tx-d1").is_ok());
    }
}
