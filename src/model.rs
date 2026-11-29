//! 核心数据结构（设计级签名落地）。阶段名与《02》§4 一致，四维结果分离。

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxPhase {
    Created,
    Checking,
    Fetching,
    Computing,
    ResultReady,
    EffectReady,
    IntentCommitted,
    Recording,
    Stopping,
    Cleaning,
    Closed,
    NeedsReview,
}

impl TxPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Checking => "Checking",
            Self::Fetching => "Fetching",
            Self::Computing => "Computing",
            Self::ResultReady => "ResultReady",
            Self::EffectReady => "EffectReady",
            Self::IntentCommitted => "IntentCommitted",
            Self::Recording => "Recording",
            Self::Stopping => "Stopping",
            Self::Cleaning => "Cleaning",
            Self::Closed => "Closed",
            Self::NeedsReview => "NeedsReview",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "Created" => Self::Created,
            "Checking" => Self::Checking,
            "Fetching" => Self::Fetching,
            "Computing" => Self::Computing,
            "ResultReady" => Self::ResultReady,
            "EffectReady" => Self::EffectReady,
            "IntentCommitted" => Self::IntentCommitted,
            "Recording" => Self::Recording,
            "Stopping" => Self::Stopping,
            "Cleaning" => Self::Cleaning,
            "Closed" => Self::Closed,
            "NeedsReview" => Self::NeedsReview,
            _ => return None,
        })
    }

    /// 《02》§4 唯一合法边。Checking → EffectReady 仅删除，调用方须另行校验操作类型。
    pub fn can_transition(self, next: Self) -> bool {
        // 与《04》DDL 的 trg_transactions_phase_legal 完全一致（31 条边）。
        // 其中 Checking→EffectReady 仅删除、NeedsReview→EffectReady 有条件，
        // 调用方必须另行校验 kind / batch_id / remote_effect。
        matches!(
            (self, next),
            (Self::Created, Self::Checking | Self::Stopping)
                | (Self::Checking, Self::Fetching | Self::EffectReady | Self::Stopping | Self::NeedsReview)
                | (Self::Fetching, Self::Computing | Self::Stopping | Self::NeedsReview)
                | (Self::Computing, Self::ResultReady | Self::Stopping | Self::NeedsReview)
                | (Self::ResultReady, Self::EffectReady | Self::Stopping | Self::NeedsReview)
                | (Self::EffectReady, Self::IntentCommitted | Self::Cleaning | Self::Stopping | Self::NeedsReview)
                | (Self::IntentCommitted, Self::Recording | Self::NeedsReview)
                | (Self::Recording, Self::EffectReady | Self::Cleaning | Self::NeedsReview)
                | (Self::Stopping, Self::Cleaning | Self::NeedsReview)
                | (Self::Cleaning, Self::Closed | Self::NeedsReview)
                | (Self::NeedsReview, Self::EffectReady | Self::Cleaning | Self::Closed)
        )
    }
}

impl fmt::Display for TxPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteEffect {
    #[default]
    NotDispatched,
    AckAccepted,
    AckRejected,
    Unknown,
}
impl RemoteEffect {
    pub fn as_str(self) -> &'static str {
        match self { Self::NotDispatched => "NotDispatched", Self::AckAccepted => "AckAccepted", Self::AckRejected => "AckRejected", Self::Unknown => "Unknown" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "NotDispatched" => Self::NotDispatched, "AckAccepted" => Self::AckAccepted, "AckRejected" => Self::AckRejected, "Unknown" => Self::Unknown, _ => return None })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RemoteObservation {
    EqualDesired, EqualExpected, Other, Absent, Unreachable,
    #[default]
    NotChecked,
}
impl RemoteObservation {
    pub fn as_str(self) -> &'static str {
        match self { Self::EqualDesired => "EqualDesired", Self::EqualExpected => "EqualExpected", Self::Other => "Other", Self::Absent => "Absent", Self::Unreachable => "Unreachable", Self::NotChecked => "NotChecked" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "EqualDesired" => Self::EqualDesired, "EqualExpected" => Self::EqualExpected, "Other" => Self::Other, "Absent" => Self::Absent, "Unreachable" => Self::Unreachable, "NotChecked" => Self::NotChecked, _ => return None })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalOutcome {
    #[default]
    NotRequested,
    Pending,
    Applied,
}
impl LocalOutcome {
    pub fn as_str(self) -> &'static str {
        match self { Self::NotRequested => "NotRequested", Self::Pending => "Pending", Self::Applied => "Applied" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "NotRequested" => Self::NotRequested, "Pending" => Self::Pending, "Applied" => Self::Applied, _ => return None })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CleanupState { Pending, #[default] Clean, Retained }
impl CleanupState {
    pub fn as_str(self) -> &'static str {
        match self { Self::Pending => "Pending", Self::Clean => "Clean", Self::Retained => "Retained" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "Pending" => Self::Pending, "Clean" => Self::Clean, "Retained" => Self::Retained, _ => return None })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchState { Preparing, ReadyToCommit, Committing, Stopping, Closed, NeedsReview }
impl BatchState {
    pub fn as_str(self) -> &'static str {
        match self { Self::Preparing => "Preparing", Self::ReadyToCommit => "ReadyToCommit", Self::Committing => "Committing", Self::Stopping => "Stopping", Self::Closed => "Closed", Self::NeedsReview => "NeedsReview" }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s { "Preparing" => Self::Preparing, "ReadyToCommit" => Self::ReadyToCommit, "Committing" => Self::Committing, "Stopping" => Self::Stopping, "Closed" => Self::Closed, "NeedsReview" => Self::NeedsReview, _ => return None })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchMode { Push, Local }
impl BatchMode {
    pub fn as_str(self) -> &'static str { match self { Self::Push => "Push", Self::Local => "Local" } }
    pub fn parse(s: &str) -> Option<Self> { match s { "Push" => Some(Self::Push), "Local" => Some(Self::Local), _ => None } }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectStatus {
    #[default]
    Unknown,
    Valid,
    PathInvalid,
    IdentityChanged,
    Archived,
}
impl ProjectStatus {
    pub fn as_str(self) -> &'static str {
        match self { Self::Unknown => "Unknown", Self::Valid => "Valid", Self::PathInvalid => "PathInvalid", Self::IdentityChanged => "IdentityChanged", Self::Archived => "Archived" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectRow {
    pub id: i64,
    pub name: String,
    pub path_display: String,
    pub status: ProjectStatus,
    pub favorite: bool,
    pub last_opened_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchRow {
    pub name: String,
    pub full_ref: String,
    pub oid: String,
    pub is_remote: bool,
    pub checked_out: bool,
    pub gone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRow {
    pub id: String,
    pub project_name: String,
    pub phase: TxPhase,
    pub remote_effect: RemoteEffect,
    pub remote_observation: RemoteObservation,
    pub local_outcome: LocalOutcome,
    pub cleanup_state: CleanupState,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitCapabilities {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub read_baseline: bool,
    pub classic: bool,
    pub fast: bool,
    pub porcelain_v2: bool,
    pub worktree_z: bool,
    pub remote_gate: bool,
}
impl GitCapabilities {
    pub fn version_string(&self) -> String { format!("{}.{}.{}", self.major, self.minor, self.patch) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_edges_match_design_table_count() {
        let all = [TxPhase::Created, TxPhase::Checking, TxPhase::Fetching, TxPhase::Computing,
            TxPhase::ResultReady, TxPhase::EffectReady, TxPhase::IntentCommitted, TxPhase::Recording,
            TxPhase::Stopping, TxPhase::Cleaning, TxPhase::Closed, TxPhase::NeedsReview];
        let mut n = 0;
        for a in all { for b in all { if a.can_transition(b) { n += 1; } } }
        assert_eq!(n, 31, "合法边数量必须与《02》§4 与 DDL 一致");
    }

    #[test]
    fn merge_cannot_skip_fetch_and_unknown_is_terminal_for_effect() {
        assert!(!TxPhase::Checking.can_transition(TxPhase::IntentCommitted));
        assert_eq!(RemoteEffect::parse("Unknown"), Some(RemoteEffect::Unknown));
        assert!(!TxPhase::Closed.can_transition(TxPhase::Checking));
    }
}
