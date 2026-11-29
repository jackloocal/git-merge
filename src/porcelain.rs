// 预留 API：远端写入门禁与 porcelain 分类已实现并测试，但远端写入在
// 服务端旧值证据核验前不接入执行路径；dead_code 为有意保留。
#![allow(dead_code)]

//! `git push --porcelain` 结构化解析器（《03》§7.5）。
//! 只把「同一次、完整、未截断、匹配冻结 ref/端点、服务端明确接受」记为 AckAccepted。
//! 只读观测、退出码、stderr 都不能升级为 ACK。解析只接受结构化行，且一条匹配记录。

use crate::error::{GfmError, Result};
use crate::model::RemoteEffect;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PorcelainKind {
    /// 空格：现有分支快进（服务端接受）
    FastForward,
    /// `-`：删除（服务端接受）
    Deleted,
    /// `=`：无需更新（不是 ACK）
    UpToDate,
    /// `*`：创建（不允许）
    Created,
    /// `+`：强制（不允许）
    Forced,
    /// `!`：拒绝，需区分来源
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    pub kind: PorcelainKind,
    pub local_ref: String,
    pub remote_ref: String,
    pub summary: String,
    /// 拒绝时的来源分类
    pub reject_source: Option<RejectSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectSource {
    /// 经验证的服务端明确拒绝（[remote rejected]）
    Server,
    /// 客户端 / hook / 传输失败——不可作为 AckRejected
    ClientOrHook,
    RemoteFailure,
    Unknown,
}

/// 端点与 ref 上下文（冻结值）。端点哈希只用于绑定证据，不落原文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedContext<'a> {
    pub remote_name: &'a str,
    pub full_ref: &'a str,
    pub endpoint_hash: &'a str,
    pub operation: ExpectedOperation,
    pub expected_old: &'a str,
    pub intended_new: Option<&'a str>, // None = 删除
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedOperation { Push, Delete }

/// 分类结果：远端效果 + 当前观测候选（由调用方写入独立维度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub effect: RemoteEffect,
    pub reason: &'static str,
    pub matched: Option<StatusLine>,
}

/// 解析完整 porcelain 输出。任何格式异常、截断、缺失均 fail closed。
pub fn parse_porcelain(text: &str, limit_bytes: usize) -> Result<Vec<StatusLine>> {
    if text.len() > limit_bytes { return Err(GfmError::Invariant("porcelain output too large")); }
    if text.contains('\0') { return Err(GfmError::Invariant("porcelain output contains NUL")); }
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() { continue; }
        // 消息行 "To <endpoint>" / "Done" / "= [up to date]" 等不作为状态行，
        // 但它们可能含敏感原文，决策不使用。只有形如 `?<ref>:<summary>` 的行才解析。
        let Some((flag_rest, after_colon)) = split_status(line) else { continue };
        let mut chars = flag_rest.chars();
        let flag = chars.next().unwrap();
        // git porcelain 在 flag 后可能有空格分隔（拒绝行常为 `! [remote rejected] ...`）。
        let local_ref = chars.as_str().trim().to_string();
        if local_ref.is_empty() { return Err(GfmError::Invariant("porcelain line missing ref")); }
        let kind = match flag {
            ' ' => PorcelainKind::FastForward,
            '-' => PorcelainKind::Deleted,
            '=' => PorcelainKind::UpToDate,
            '*' => PorcelainKind::Created,
            '+' => PorcelainKind::Forced,
            '!' => PorcelainKind::Rejected,
            _ => return Err(GfmError::Invariant("porcelain unknown flag")),
        };
        let (remote_ref, summary) = parse_target(after_colon);
        let reject_source = if kind == PorcelainKind::Rejected {
            Some(classify_reject(line))
        } else { None };
        lines.push(StatusLine { kind, local_ref, remote_ref, summary, reject_source });
    }
    Ok(lines)
}

/// 状态行格式：` <flag><local-ref>:<summary>`；flag 固定出现在行首。
fn split_status(line: &str) -> Option<(&str, &str)> {
    let first = line.as_bytes().first().copied()?;
    if !matches!(first, b' ' | b'-' | b'=' | b'*' | b'+' | b'!') { return None; }
    // 以 ": " 或 ":" 分隔；remote ref 部分在 summary 中（例如 "refs/heads/main: main -> main"）。
    let pos = line.find(':')?;
    Some((&line[..pos], &line[pos + 1..]))
}

fn parse_target(after_colon: &str) -> (String, String) {
    // porcelain 的 summary 形如 " main -> main ([new branch])" 或 "old..new"。
    // remote ref 由上下文注入（git 并不在所有版本输出完整 remote ref），这里只保留原文摘要。
    let summary = after_colon.trim().to_string();
    (String::new(), summary)
}

fn classify_reject(line: &str) -> RejectSource {
    if line.contains("[remote rejected]") { RejectSource::Server }
    else if line.contains("[remote failure]") { RejectSource::RemoteFailure }
    else if line.contains("[rejected]") || line.contains("pre-push") || line.contains("hook") {
        RejectSource::ClientOrHook
    } else { RejectSource::Unknown }
}

/// 分类：只有匹配冻结 ref 且服务端明确接受的记录才记 ACK。
/// 端点绑定由调用方在写入 attempt_outcomes 前完成（同次 attempt 的门禁证据）。
pub fn classify(lines: &[StatusLine], ctx: &ExpectedContext<'_>, truncated: bool, exited_zero: bool) -> Result<Classification> {
    if truncated {
        return Ok(Classification { effect: RemoteEffect::Unknown, reason: "truncated", matched: None });
    }
    let matching: Vec<&StatusLine> = lines.iter()
        .filter(|l| l.local_ref == ctx.full_ref || l.remote_ref == ctx.full_ref || l.summary.contains(ctx.full_ref))
        .collect();
    if matching.len() != 1 {
        return Ok(Classification { effect: RemoteEffect::Unknown, reason: "no-unique-match", matched: None });
    }
    let line = matching[0];
    match (ctx.operation, line.kind) {
        (ExpectedOperation::Push, PorcelainKind::FastForward)
            if exited_zero && ctx.intended_new.is_some() => {
            Ok(Classification { effect: RemoteEffect::AckAccepted, reason: "porcelain-accepted", matched: Some(line.clone()) })
        }
        (ExpectedOperation::Delete, PorcelainKind::Deleted) if exited_zero => {
            Ok(Classification { effect: RemoteEffect::AckAccepted, reason: "porcelain-accepted", matched: Some(line.clone()) })
        }
        (ExpectedOperation::Push, PorcelainKind::UpToDate) => {
            // `=` 不是 ACK；必须由独立 no_dispatch + EqualDesired 证据才能记无操作。
            Ok(Classification { effect: RemoteEffect::Unknown, reason: "up-to-date-not-ack", matched: Some(line.clone()) })
        }
        (_, PorcelainKind::Rejected) => {
            if line.reject_source == Some(RejectSource::Server) {
                Ok(Classification { effect: RemoteEffect::AckRejected, reason: "server-rejected", matched: Some(line.clone()) })
            } else {
                // 客户端/hook/传输拒绝：无发送边界证据时 Unknown。
                Ok(Classification { effect: RemoteEffect::Unknown, reason: "client-or-hook-reject", matched: Some(line.clone()) })
            }
        }
        (_, PorcelainKind::Created | PorcelainKind::Forced) => {
            Ok(Classification { effect: RemoteEffect::Unknown, reason: "forbidden-status", matched: Some(line.clone()) })
        }
        _ => Ok(Classification { effect: RemoteEffect::Unknown, reason: "unexpected-status", matched: Some(line.clone()) }),
    }
}

/// 端点标识：只取 scheme://host（脱敏），不含 userinfo/query。
pub fn endpoint_hash(endpoint: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let scheme_end = endpoint.find("://").ok_or_else(|| GfmError::GitEnv("端点非 URL".into()))?;
    let scheme = &endpoint[..scheme_end];
    if !matches!(scheme, "https" | "http" | "ssh" | "git") {
        return Err(GfmError::GitEnv("端点传输协议不在允许集合".into()));
    }
    let rest = &endpoint[scheme_end + 3..];
    // userinfo 在最后一个 @ 之前；主机部分不得含 ? 或凭据。
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host.contains('?') || host.contains(':') {
        return Err(GfmError::GitEnv("端点主机为空或含 query/端口".into()));
    }
    Ok(format!("{:x}", Sha256::digest(host.as_bytes())))
}

/// 读端点标识（Fetch 快照绑定）：URL 端点走脱敏 endpoint_hash；
/// 本地路径端点（离线夹具/文件传输远端）直接哈希原串（路径不含 userinfo）。
/// 写端点标识一律使用严格的 endpoint_hash（由 gate 校验 scheme 集合）。
pub fn endpoint_hash_read(endpoint: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    if endpoint.contains("://") {
        return endpoint_hash(endpoint);
    }
    Ok(format!("{:x}", Sha256::digest(endpoint.as_bytes())))
}

/// 防止重复/伪造的多条状态行：完整输出中每个 ref 只能出现一次。
pub fn unique_refs(lines: &[StatusLine]) -> bool {
    let mut seen = HashSet::new();
    lines.iter().all(|l| seen.insert(l.local_ref.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_forward_is_ack_only_with_matching_ref_and_exit_zero() {
        let lines = parse_porcelain(" refs/heads/master: old..new\nDone\n", 4096).unwrap();
        let ctx = ExpectedContext {
            remote_name: "origin", full_ref: "refs/heads/master", endpoint_hash: &"a".repeat(64),
            operation: ExpectedOperation::Push, expected_old: &"b".repeat(40), intended_new: Some(&"c".repeat(40)),
        };
        let c = classify(&lines, &ctx, false, true).unwrap();
        assert_eq!(c.effect, RemoteEffect::AckAccepted);
        let c2 = classify(&lines, &ctx, false, false).unwrap();
        assert_eq!(c2.effect, RemoteEffect::Unknown);
    }

    #[test]
    fn up_to_date_is_never_ack() {
        let lines = parse_porcelain("= refs/heads/master: [up to date]\n", 4096).unwrap();
        let ctx = ExpectedContext {
            remote_name: "origin", full_ref: "refs/heads/master", endpoint_hash: &"a".repeat(64),
            operation: ExpectedOperation::Push, expected_old: &"b".repeat(40), intended_new: Some(&"c".repeat(40)),
        };
        assert_eq!(classify(&lines, &ctx, false, true).unwrap().effect, RemoteEffect::Unknown);
    }

    #[test]
    fn server_reject_vs_hook_reject() {
        let server = parse_porcelain("! refs/heads/master: [remote rejected] master -> master (protected)\n", 4096).unwrap();
        let hook = parse_porcelain("! refs/heads/master: [rejected] master -> master (pre-push hook)\n", 4096).unwrap();
        let ctx = ExpectedContext {
            remote_name: "origin", full_ref: "refs/heads/master", endpoint_hash: &"a".repeat(64),
            operation: ExpectedOperation::Push, expected_old: &"b".repeat(40), intended_new: Some(&"c".repeat(40)),
        };
        assert_eq!(classify(&server, &ctx, false, false).unwrap().effect, RemoteEffect::AckRejected);
        assert_eq!(classify(&hook, &ctx, false, false).unwrap().effect, RemoteEffect::Unknown);
    }

    #[test]
    fn truncated_output_is_unknown() {
        let lines = parse_porcelain(" refs/heads/master: old..new", 4096).unwrap();
        let ctx = ExpectedContext {
            remote_name: "origin", full_ref: "refs/heads/master", endpoint_hash: &"a".repeat(64),
            operation: ExpectedOperation::Push, expected_old: &"b".repeat(40), intended_new: Some(&"c".repeat(40)),
        };
        assert_eq!(classify(&lines, &ctx, true, true).unwrap().effect, RemoteEffect::Unknown);
    }

    #[test]
    fn create_and_force_are_forbidden() {
        let made = parse_porcelain("* refs/heads/new: [new branch]\n", 4096).unwrap();
        let ctx = ExpectedContext {
            remote_name: "origin", full_ref: "refs/heads/new", endpoint_hash: &"a".repeat(64),
            operation: ExpectedOperation::Push, expected_old: &"b".repeat(40), intended_new: None,
        };
        assert_eq!(classify(&made, &ctx, false, true).unwrap().effect, RemoteEffect::Unknown);
    }

    #[test]
    fn endpoint_hash_ignores_userinfo_and_query() {
        let a = endpoint_hash("https://user:pw@git.example.test/org/repo.git?x=1").unwrap();
        let b = endpoint_hash("https://git.example.test/other.git").unwrap();
        assert_eq!(a, b); // 只绑定主机，符合脱敏端点标识口径
        assert!(endpoint_hash("ext::ssh").is_err());
    }
}
