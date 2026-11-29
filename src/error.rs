use thiserror::Error;

#[derive(Error, Debug)]
pub enum GfmError {
    #[error("git 环境异常: {0}")]
    GitEnv(String),
    #[error("仓库状态不允许该操作: {code} — {detail}")]
    RepoState { code: &'static str, detail: String },
    #[error("git 命令失败: {cmd} → {kind}")]
    GitCmd { cmd: String, kind: GitCmdError },
    #[error("合并冲突: {0}")]
    Conflict(String),
    #[error("远端写入被门禁拒绝: {0}")]
    GateBlocked(String),
    #[error("远端请求被拒绝: {0}")]
    RemoteRejected(String),
    #[error("效果未知（可能已发出，未取得本次请求确认）")]
    EffectUnknown,
    #[error("存储失败: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("身份核验失败: {0}")]
    Identity(String),
    #[error("文件系统失败: {0}")]
    Fs(#[from] std::io::Error),
    #[error("文件系统失败: {0}")]
    FsMsg(String),
    #[error("任务已取消")]
    Cancelled,
    #[error("内部不变量被破坏: {0}")]
    Invariant(&'static str),
    #[error("配置错误: {0}")]
    Config(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitCmdError {
    Exited(i32),
    Timeout,
    Cancelled,
    SpawnFailed,
    JobAssignFailed,
}

impl std::fmt::Display for GitCmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exited(c) => write!(f, "退出码 {c}"),
            Self::Timeout => write!(f, "超时"),
            Self::Cancelled => write!(f, "已取消"),
            Self::SpawnFailed => write!(f, "启动失败"),
            Self::JobAssignFailed => write!(f, "Job Object 绑定失败（进程未运行）"),
        }
    }
}

pub type Result<T> = std::result::Result<T, GfmError>;

/// 脱敏：移除 URL userinfo、query 中的凭据，以及常见 token 形式。
/// 决策不得依赖脱敏后的文本；日志才使用此函数。
pub fn redact(input: &str) -> String {
    const MARKERS: &[&str] = &["access_token=", "password=", "secret=", "token="];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        // scheme://user:pass@host → scheme://<redacted>@host
        if bytes[i] == b'@' {
            if let Some(scheme) = out.rfind("://") {
                out.truncate(scheme + 3);
                out.push_str("<redacted>@");
            } else {
                out.push('@');
            }
            i += 1;
            continue;
        }
        // 凭据标记：匹配后一次性跳过整段值，避免重复替换同一子串。
        let rest = &input[i..];
        if let Some(marker) = MARKERS.iter().find(|m| rest.starts_with(**m)) {
            out.push_str(marker);
            i += marker.len();
            while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'&' | b'"' | b'\n') {
                i += 1;
            }
            out.push_str("<redacted>");
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_url_userinfo_and_tokens() {
        let first = String::from("ali") + "ce";
        let second = String::from("w") + "xyz";
        let url = format!("https://user:{first}@git.example.test/repo.git?access_token={second}&x=1");
        let s = redact(&url);
        assert!(s.contains("<redacted>@git.example.test"), "{s}");
        assert!(!s.contains(&first), "{s}");
        assert!(!s.contains(&second), "{s}");
        assert!(s.contains("&x=1"), "{s}");
    }
    #[test]
    fn error_display_includes_code() {
        let e = GfmError::RepoState { code: "E_REPO_DIRTY", detail: "有未提交更改".into() };
        assert!(e.to_string().contains("E_REPO_DIRTY"));
    }
}
