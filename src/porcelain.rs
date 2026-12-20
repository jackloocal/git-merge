//! `git push --porcelain` 结构化解析器（《03》§7.5）。
//! 只把「同一次、完整、未截断、匹配冻结 ref/端点、服务端明确接受」记为 AckAccepted。
//! 只读观测、退出码、stderr 都不能升级为 ACK。解析只接受结构化行，且一条匹配记录。

use crate::error::{GfmError, Result};
use crate::git::{is_full_branch_ref, is_oid};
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
    /// Redacted identity for the single transport endpoint reported by Git.
    pub endpoint_identity: String,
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
    /// SHA-256 of the normalized endpoint after removing URL/SCP credentials.
    pub expected_endpoint_identity: &'a str,
    pub operation: ExpectedOperation,
    pub expected_old: &'a str,
    pub intended_new: Option<&'a str>, // None = 删除
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedOperation {
    Push,
    Delete,
}

/// 分类结果：远端效果 + 当前观测候选（由调用方写入独立维度）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub effect: RemoteEffect,
    pub reason: &'static str,
    pub matched: Option<StatusLine>,
}

/// 解析完整 porcelain 输出。任何格式异常、截断、缺失均 fail closed。
pub fn parse_porcelain(text: &str, limit_bytes: usize) -> Result<Vec<StatusLine>> {
    if text.len() > limit_bytes {
        return Err(GfmError::Invariant("porcelain output too large"));
    }
    if text.contains('\0') {
        return Err(GfmError::Invariant("porcelain output contains NUL"));
    }
    if text.is_empty() || !text.ends_with('\n') {
        return Err(GfmError::Invariant("porcelain output is incomplete"));
    }
    let mut endpoint_identity = None;
    let mut statuses_started = false;
    let mut done_seen = false;
    let mut lines = Vec::new();
    for raw in text.split_terminator('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() {
            return Err(GfmError::Invariant(
                "porcelain output contains an empty line",
            ));
        }
        if let Some(endpoint) = line.strip_prefix("To ") {
            if endpoint_identity.is_some() || statuses_started || done_seen || endpoint.is_empty() {
                return Err(GfmError::Invariant(
                    "porcelain To header is missing, duplicate, or misplaced",
                ));
            }
            endpoint_identity = Some(endpoint_identity_for(endpoint)?);
            continue;
        }
        if line == "Done" {
            if !statuses_started || done_seen {
                return Err(GfmError::Invariant(
                    "porcelain Done marker is missing, duplicate, or misplaced",
                ));
            }
            done_seen = true;
            continue;
        }
        if done_seen {
            return Err(GfmError::Invariant("porcelain output follows Done marker"));
        }
        statuses_started = true;
        // Git's machine format is exactly <flag> TAB <from>:<to> TAB <summary>.
        // Never recover a target from the free-form summary.
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() != 3 || fields[0].len() != 1 || fields[2].is_empty() {
            return Err(GfmError::Invariant("porcelain status line is malformed"));
        }
        let kind = match fields[0].as_bytes()[0] {
            b' ' => PorcelainKind::FastForward,
            b'-' => PorcelainKind::Deleted,
            b'=' => PorcelainKind::UpToDate,
            b'*' => PorcelainKind::Created,
            b'+' => PorcelainKind::Forced,
            b'!' => PorcelainKind::Rejected,
            _ => return Err(GfmError::Invariant("porcelain unknown flag")),
        };
        let (local_ref, remote_ref) = fields[1]
            .split_once(':')
            .ok_or(GfmError::Invariant("porcelain ref pair is missing"))?;
        if !is_full_branch_ref(remote_ref)
            || remote_ref.chars().any(char::is_control)
            || (!local_ref.is_empty() && !is_oid(local_ref) && !is_full_branch_ref(local_ref))
            || local_ref.chars().any(char::is_control)
            || (local_ref.is_empty()
                && !matches!(kind, PorcelainKind::Deleted | PorcelainKind::Rejected))
        {
            return Err(GfmError::Invariant("porcelain ref pair is invalid"));
        }
        let summary = fields[2].to_string();
        let reject_source = if kind == PorcelainKind::Rejected {
            Some(classify_reject(&summary))
        } else {
            None
        };
        lines.push(StatusLine {
            kind,
            local_ref: local_ref.into(),
            remote_ref: remote_ref.into(),
            summary,
            endpoint_identity: endpoint_identity.clone().unwrap_or_default(),
            reject_source,
        });
    }
    if endpoint_identity.is_none() || !done_seen || lines.is_empty() {
        return Err(GfmError::Invariant(
            "porcelain report is missing To, status, or Done",
        ));
    }
    Ok(lines)
}

/// Normalize a transport endpoint to a credential-free identity and hash it so neither
/// credentials nor query tokens need to remain in the parsed report context.
pub fn endpoint_identity_for(endpoint: &str) -> Result<String> {
    if endpoint.is_empty() || endpoint.chars().any(char::is_control) {
        return Err(GfmError::Invariant(
            "porcelain endpoint is empty or contains control characters",
        ));
    }
    let normalized = if let Some((scheme, rest)) = endpoint.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "https" | "http" | "ssh" | "git" | "file") {
            return Err(GfmError::Invariant(
                "porcelain endpoint scheme is unsupported",
            ));
        }
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        if scheme != "file" && authority.is_empty() {
            return Err(GfmError::Invariant("porcelain endpoint host is missing"));
        }
        format!(
            "{scheme}://{}{}",
            authority.to_ascii_lowercase(),
            &rest[authority_end..]
        )
    } else if let Some((authority, path)) = scp_endpoint_parts(endpoint) {
        // SCP-style SSH URL, e.g. user@host:repo.git. Git omits `user@` in `To`.
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, rest)| rest);
        if host.is_empty() || path.is_empty() {
            return Err(GfmError::Invariant("SCP endpoint host or path is missing"));
        }
        format!("{}:{path}", host.to_ascii_lowercase())
    } else {
        // The product targets Windows; path case and slash direction are not identity.
        endpoint.replace('\\', "/").to_ascii_lowercase()
    };
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(normalized.as_bytes())))
}

/// Git accepts both user@host:path and host:path. A colon before the first slash
/// denotes SSH, except for Windows drive paths. Keep the remote path case intact.
pub(crate) fn scp_endpoint_parts(endpoint: &str) -> Option<(&str, &str)> {
    if endpoint.contains('\\')
        || (endpoint.as_bytes().get(1) == Some(&b':')
            && endpoint.as_bytes()[0].is_ascii_alphabetic())
    {
        return None;
    }
    let first_colon = endpoint.find(':')?;
    let separator = if let Some(bracket) = endpoint[..first_colon].find('[') {
        endpoint[bracket..].find("]:")? + bracket + 1
    } else {
        first_colon
    };
    if endpoint[..separator].contains('/') {
        return None;
    }
    Some((&endpoint[..separator], &endpoint[separator + 1..]))
}

fn classify_reject(line: &str) -> RejectSource {
    if line.starts_with("[remote rejected]") {
        RejectSource::Server
    } else if line.starts_with("[remote failure]") {
        RejectSource::RemoteFailure
    } else if line.starts_with("[rejected]") || line.contains("pre-push") || line.contains("hook") {
        RejectSource::ClientOrHook
    } else {
        RejectSource::Unknown
    }
}

/// 分类：只有匹配冻结 ref 且服务端明确接受的记录才记 ACK。
/// 端点绑定由调用方在写入 attempt_outcomes 前完成（同次 attempt 的门禁证据）。
pub fn classify(
    lines: &[StatusLine],
    ctx: &ExpectedContext<'_>,
    truncated: bool,
    exited_zero: bool,
) -> Result<Classification> {
    if truncated {
        return Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "truncated",
            matched: None,
        });
    }
    if lines.len() != 1 || !unique_refs(lines) || lines[0].remote_ref != ctx.full_ref {
        return Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "no-unique-match",
            matched: None,
        });
    }
    let line = &lines[0];
    if line.endpoint_identity != ctx.expected_endpoint_identity {
        return Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "endpoint-mismatch",
            matched: None,
        });
    }
    let source_matches = match ctx.operation {
        ExpectedOperation::Push => ctx.intended_new.is_some_and(|oid| line.local_ref == oid),
        ExpectedOperation::Delete => line.local_ref.is_empty(),
    };
    if !source_matches {
        return Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "source-mismatch",
            matched: None,
        });
    }
    match (ctx.operation, line.kind) {
        (ExpectedOperation::Push, PorcelainKind::FastForward)
            if exited_zero && ctx.intended_new.is_some() =>
        {
            Ok(Classification {
                effect: RemoteEffect::AckAccepted,
                reason: "porcelain-accepted",
                matched: Some(line.clone()),
            })
        }
        (ExpectedOperation::Delete, PorcelainKind::Deleted) if exited_zero => Ok(Classification {
            effect: RemoteEffect::AckAccepted,
            reason: "porcelain-accepted",
            matched: Some(line.clone()),
        }),
        (ExpectedOperation::Push, PorcelainKind::UpToDate) => {
            // `=` 不是 ACK；必须由独立 no_dispatch + EqualDesired 证据才能记无操作。
            Ok(Classification {
                effect: RemoteEffect::Unknown,
                reason: "up-to-date-not-ack",
                matched: Some(line.clone()),
            })
        }
        (_, PorcelainKind::Rejected) => {
            if !exited_zero && line.reject_source == Some(RejectSource::Server) {
                Ok(Classification {
                    effect: RemoteEffect::AckRejected,
                    reason: "server-rejected",
                    matched: Some(line.clone()),
                })
            } else {
                // 客户端/hook/传输拒绝：无发送边界证据时 Unknown。
                Ok(Classification {
                    effect: RemoteEffect::Unknown,
                    reason: "client-or-hook-reject",
                    matched: Some(line.clone()),
                })
            }
        }
        (_, PorcelainKind::Created | PorcelainKind::Forced) => Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "forbidden-status",
            matched: Some(line.clone()),
        }),
        _ => Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "unexpected-status",
            matched: Some(line.clone()),
        }),
    }
}

/// Parse and classify the raw stdout as one operation. Invalid UTF-8, malformed
/// output, truncation, or extra status rows all result in a non-ACK classification.
pub fn classify_output(
    stdout: &[u8],
    ctx: &ExpectedContext<'_>,
    truncated: bool,
    exited_zero: bool,
) -> Result<Classification> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| GfmError::Invariant("porcelain output is not UTF-8"))?;
    let lines = parse_porcelain(text, 2 * 1024 * 1024)?;
    if !unique_refs(&lines) {
        return Ok(Classification {
            effect: RemoteEffect::Unknown,
            reason: "duplicate-target",
            matched: None,
        });
    }
    classify(&lines, ctx, truncated, exited_zero)
}

/// 冻结完整实际端点的摘要。只存摘要，不存 URL 原文或其中的凭据。
pub fn endpoint_hash(endpoint: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let scheme_end = endpoint
        .find("://")
        .ok_or_else(|| GfmError::GitEnv("端点非 URL".into()))?;
    let scheme = &endpoint[..scheme_end];
    if !matches!(scheme, "https" | "http" | "ssh" | "git") {
        return Err(GfmError::GitEnv("端点传输协议不在允许集合".into()));
    }
    let rest = &endpoint[scheme_end + 3..];
    // userinfo 在最后一个 @ 之前；主机部分不得含 ? 或凭据。
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if host.is_empty() || host.contains('?') || endpoint.contains(char::is_whitespace) {
        return Err(GfmError::GitEnv("端点主机为空或格式非法".into()));
    }
    Ok(format!("{:x}", Sha256::digest(endpoint.as_bytes())))
}

/// Fetch 和已解析推送端点的完整摘要；支持 URL、SCP 地址与本地路径。
/// 验证端点的调用方负责落实 URL 重写与实际读写路由。
pub fn endpoint_hash_read(endpoint: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    if endpoint.is_empty() || endpoint.chars().any(char::is_control) {
        return Err(GfmError::GitEnv("端点为空或包含控制字符".into()));
    }
    if let Some((scheme, _)) = endpoint.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "https" | "http" | "ssh" | "git" | "file"
        ) {
            return Err(GfmError::GitEnv("端点传输协议不受支持".into()));
        }
    }
    Ok(format!("{:x}", Sha256::digest(endpoint.as_bytes())))
}

/// 防止重复/伪造的多条状态行：完整输出中每个 ref 只能出现一次。
pub fn unique_refs(lines: &[StatusLine]) -> bool {
    let mut seen = HashSet::new();
    lines.iter().all(|l| seen.insert(l.remote_ref.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "refs/heads/main";
    const REMOTE: &str = "https://git.example.test/org/repo.git";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn context<'a>(endpoint: &'a str, oid: &'a str, full: &'a str) -> ExpectedContext<'a> {
        ExpectedContext {
            remote_name: "origin",
            full_ref: full,
            endpoint_hash: "endpoint-hash",
            expected_endpoint_identity: endpoint,
            operation: ExpectedOperation::Push,
            expected_old: OLD,
            intended_new: Some(oid),
        }
    }

    fn report(endpoint: &str, statuses: &str) -> String {
        format!("To {endpoint}\n{statuses}Done\n")
    }

    #[test]
    fn fast_forward_is_ack_only_with_matching_ref_and_exit_zero() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, FULL);
        let lines = parse_porcelain(
            &report(REMOTE, &format!(" \t{oid}:{FULL}\told..new\n")),
            4096,
        )
        .unwrap();
        let c = classify(&lines, &ctx, false, true).unwrap();
        assert_eq!(c.effect, RemoteEffect::AckAccepted);
        let c2 = classify(&lines, &ctx, false, false).unwrap();
        assert_eq!(c2.effect, RemoteEffect::Unknown);
    }

    #[test]
    fn up_to_date_is_never_ack() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, FULL);
        let lines = parse_porcelain(
            &report(REMOTE, &format!("=\t{oid}:{FULL}\t[up to date]\n")),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&lines, &ctx, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
    }

    #[test]
    fn server_reject_vs_hook_reject() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, FULL);
        let server = parse_porcelain(
            &report(
                REMOTE,
                &format!("!\t{oid}:{FULL}\t[remote rejected] (protected)\n"),
            ),
            4096,
        )
        .unwrap();
        let hook = parse_porcelain(
            &report(
                REMOTE,
                &format!("!\t{oid}:{FULL}\t[rejected] (pre-push hook)\n"),
            ),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&server, &ctx, false, false).unwrap().effect,
            RemoteEffect::AckRejected
        );
        assert_eq!(
            classify(&server, &ctx, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
        assert_eq!(
            classify(&hook, &ctx, false, false).unwrap().effect,
            RemoteEffect::Unknown
        );
    }

    #[test]
    fn truncated_output_is_unknown() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, FULL);
        let lines = parse_porcelain(
            &report(REMOTE, &format!(" \t{oid}:{FULL}\told..new\n")),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&lines, &ctx, true, true).unwrap().effect,
            RemoteEffect::Unknown
        );
    }

    #[test]
    fn create_and_force_are_forbidden() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, "refs/heads/new");
        let made = parse_porcelain(
            &report(REMOTE, &format!("*\t{oid}:refs/heads/new\t[new branch]\n")),
            4096,
        )
        .unwrap();
        let forced = parse_porcelain(
            &report(
                REMOTE,
                &format!("+\t{oid}:refs/heads/new\told...new (forced update)\n"),
            ),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&made, &ctx, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
        assert_eq!(
            classify(&forced, &ctx, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
    }

    #[test]
    fn endpoint_hash_binds_the_exact_repository_and_accepts_ports() {
        let a = endpoint_hash("https://user:pw@git.example.test/org/repo.git?x=1").unwrap();
        let b = endpoint_hash("https://git.example.test/other.git").unwrap();
        assert_ne!(a, b);
        assert_ne!(
            endpoint_hash("ssh://git.example.test:2222/one.git").unwrap(),
            endpoint_hash("ssh://git.example.test:2222/two.git").unwrap()
        );
        assert!(endpoint_hash("ext::ssh").is_err());
        assert_eq!(
            endpoint_identity_for("https://alice:pw@GIT.EXAMPLE.TEST/org/repo.git").unwrap(),
            endpoint_identity_for("https://git.example.test/org/repo.git").unwrap(),
            "the transport display omits credentials but must retain host and path identity"
        );
        assert_eq!(
            endpoint_identity_for("alice@git.example.test:org/repo.git").unwrap(),
            endpoint_identity_for("git.example.test:org/repo.git").unwrap(),
        );
        assert_eq!(
            endpoint_identity_for("git@HOST:Org/Repo.git").unwrap(),
            endpoint_identity_for("host:Org/Repo.git").unwrap(),
        );
        assert_ne!(
            endpoint_identity_for("host:Org/Repo.git").unwrap(),
            endpoint_identity_for("host:org/repo.git").unwrap(),
        );
        assert_eq!(
            endpoint_identity_for("git@[2001:db8::1]:Org/Repo.git").unwrap(),
            endpoint_identity_for("[2001:db8::1]:Org/Repo.git").unwrap(),
        );
        assert_eq!(
            endpoint_identity_for("C:\\Work\\Repo.git").unwrap(),
            endpoint_identity_for("c:/work/repo.git").unwrap(),
        );
        assert_eq!(
            endpoint_identity_for("git@HOST:Org/Repo[1].git").unwrap(),
            endpoint_identity_for("host:Org/Repo[1].git").unwrap(),
        );
    }

    #[test]
    fn summaries_prefixes_duplicate_targets_and_extra_updates_cannot_match() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let expected = context(&endpoint, &oid, FULL);
        let other = parse_porcelain(
            &report(
                REMOTE,
                &format!(" \t{oid}:refs/heads/main-backup\t{FULL}\n"),
            ),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&other, &expected, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
        let line = format!(" \t{oid}:{FULL}\told..new\n");
        let duplicate = parse_porcelain(&report(REMOTE, &format!("{line}{line}")), 4096).unwrap();
        assert!(!unique_refs(&duplicate));
        assert_eq!(
            classify(&duplicate, &expected, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
        let extra = parse_porcelain(
            &report(
                REMOTE,
                &format!("{line} \t{oid}:refs/heads/other\told..new\n"),
            ),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&extra, &expected, false, true).unwrap().effect,
            RemoteEffect::Unknown
        );
        let wrong_source = parse_porcelain(
            &report(REMOTE, &format!(" \t{}:{FULL}\told..new\n", "d".repeat(40))),
            4096,
        )
        .unwrap();
        assert_eq!(
            classify(&wrong_source, &expected, false, true)
                .unwrap()
                .effect,
            RemoteEffect::Unknown
        );
    }

    #[test]
    fn malformed_and_incomplete_machine_output_is_rejected() {
        let oid = "c".repeat(40);
        assert!(parse_porcelain(" refs/heads/main: old..new\n", 4096).is_err());
        assert!(parse_porcelain(&format!("To {REMOTE}\n \t{oid}:{FULL}\told..new"), 4096).is_err());
        assert!(
            parse_porcelain(
                &format!("Done\nTo {REMOTE}\n!\t:{FULL}\t[rejected]\n"),
                4096
            )
            .is_err()
        );
        assert!(parse_porcelain("unrecognized output\n", 4096).is_err());
        let valid = report(REMOTE, &format!("-\t:{FULL}\t[deleted]\n"));
        assert!(parse_porcelain(&valid, 4096).is_ok());
    }

    #[test]
    fn endpoint_and_done_envelope_must_be_unique_matched_and_terminal() {
        let oid = "c".repeat(40);
        let identity = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&identity, &oid, FULL);
        let status = format!(" \t{oid}:{FULL}\told..new\n");
        for invalid in [
            format!("{status}Done\n"),
            format!("To {REMOTE}\nTo {REMOTE}\n{status}Done\n"),
            format!("To {REMOTE}\nDone\n{status}"),
            format!("To {REMOTE}\n{status}Done\nDone\n"),
            format!("To {REMOTE}\n{status}Done\nextra\n"),
        ] {
            assert!(
                parse_porcelain(&invalid, 4096).is_err(),
                "accepted envelope {invalid:?}"
            );
        }
        let wrong = report("https://other.example.test/org/repo.git", &status);
        assert_eq!(
            classify_output(wrong.as_bytes(), &ctx, false, true)
                .unwrap()
                .effect,
            RemoteEffect::Unknown
        );
        let wrong_scheme = report("http://git.example.test/org/repo.git", &status);
        assert_eq!(
            classify_output(wrong_scheme.as_bytes(), &ctx, false, true)
                .unwrap()
                .effect,
            RemoteEffect::Unknown
        );
        let missing = format!("{status}Done\n");
        assert!(classify_output(missing.as_bytes(), &ctx, false, true).is_err());
    }

    #[test]
    fn classify_output_rejects_non_utf8_and_overlong_output() {
        let oid = "c".repeat(40);
        let endpoint = endpoint_identity_for(REMOTE).unwrap();
        let ctx = context(&endpoint, &oid, FULL);
        assert!(classify_output(&[0xff], &ctx, false, true).is_err());
        assert!(classify_output(&vec![b'x'; 2 * 1024 * 1024 + 1], &ctx, false, true).is_err());
    }
}
