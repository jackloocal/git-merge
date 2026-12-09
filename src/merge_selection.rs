//! Stable identities and generation-scoped branch candidates for merge pages.
use crate::error::{GfmError, Result};
use crate::git::GitRunner;
use crate::process::STD_TIMEOUT_LOCAL;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProjectChoice {
    pub id: i64,
    pub name: String,
    pub path: String,
}
impl ProjectChoice {
    pub fn label(&self) -> String { format!("{} — {} [#{}]", self.name, self.path, self.id) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefKind { Local, Origin }
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub full_ref: String,
    pub short: String,
    pub kind: RefKind,
}
impl Candidate {
    pub fn label(&self) -> String {
        format!("{}  ({})", self.short, if self.kind == RefKind::Local { "本地" } else { "origin" })
    }
}

/// Parse explicit refname + symref output. Reject malformed or non-UTF-8 output rather
/// than guessing whether a remote tracking ref (in particular origin/HEAD) is symbolic.
pub(crate) fn parse_refs(bytes: &[u8]) -> Result<Vec<Candidate>> {
    let text = std::str::from_utf8(bytes).map_err(|_| GfmError::Config("分支名不是有效 UTF-8".into()))?;
    let mut refs = Vec::new();
    for raw_line in text.split_terminator('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let mut fields = line.split('\0');
        let full = fields.next().unwrap_or("");
        let symref = fields.next().ok_or_else(|| GfmError::Config("分支列表缺少符号引用信息".into()))?;
        if fields.next().is_some() || full.is_empty() {
            return Err(GfmError::Config("分支列表格式错误".into()));
        }
        if !symref.is_empty() { continue; }
        let (kind, short) = if let Some(s) = full.strip_prefix("refs/heads/") {
            (RefKind::Local, s)
        } else if let Some(s) = full.strip_prefix("refs/remotes/origin/") {
            (RefKind::Origin, s)
        } else { continue };
        if short.is_empty() || !crate::git::is_full_branch_ref(&format!("refs/heads/{short}")) {
            return Err(GfmError::Config("分支列表包含无效引用".into()));
        }
        refs.push(Candidate { full_ref: full.into(), short: short.into(), kind });
    }
    Ok(refs)
}

pub(crate) fn read_candidates(git: &GitRunner, path: &Path) -> Result<Vec<Candidate>> {
    let args: Vec<OsString> = ["for-each-ref", "--format=%(refname)%00%(symref)", "refs/heads/", "refs/remotes/origin/"]
        .iter().map(OsString::from).collect();
    let out = git.run(&args, Some(path), true, STD_TIMEOUT_LOCAL, None)?;
    if out.code != Some(0) || out.truncated {
        return Err(GfmError::Config("无法读取完整的分支和符号引用列表".into()));
    }
    parse_refs(&out.stdout)
}

pub(crate) fn common_refs(lists: impl IntoIterator<Item = Vec<Candidate>>) -> Vec<Candidate> {
    let mut lists = lists.into_iter();
    let mut common = lists.next().unwrap_or_default();
    for refs in lists {
        let present: HashSet<_> = refs.into_iter().map(|r| r.full_ref).collect();
        common.retain(|r| present.contains(&r.full_ref));
    }
    common
}

#[derive(Default)]
pub(crate) struct BatchSelection {
    pub members: Vec<ProjectChoice>,
    refs: Vec<Candidate>,
    generation: u64,
    pub source: Option<Candidate>,
    pub target: Option<Candidate>,
}

impl BatchSelection {
    pub fn begin_load(&mut self, members: Vec<ProjectChoice>) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.members = members;
        self.refs.clear();
        self.source = None;
        self.target = None;
        self.generation
    }

    pub fn complete(&mut self, generation: u64, refs: Vec<Candidate>) -> bool {
        if self.generation != generation { return false; }
        self.refs = refs;
        true
    }

    pub fn matches(&self, kind: RefKind, query: &str) -> Vec<Candidate> {
        let query = query.trim().to_lowercase();
        self.refs.iter().filter(|r| r.kind == kind && r.short.to_lowercase().contains(&query))
            .cloned().collect()
    }

    pub fn selected(&self, source_kind: RefKind, target_kind: RefKind) -> Option<(&str, &str)> {
        let source = self.source.as_ref()?;
        let target = self.target.as_ref()?;
        if source.kind != source_kind || target.kind != target_kind || source.short == target.short
            || !self.refs.contains(source) || !self.refs.contains(target) {
            return None;
        }
        Some((&source.short, &target.short))
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    pub project: Option<ProjectChoice>,
    pub project_matches: Vec<ProjectChoice>,
    pub refs: Vec<Candidate>,
    pub source_matches: Vec<Candidate>,
    pub target_matches: Vec<Candidate>,
    pub source: Option<Candidate>,
    pub target: Option<Candidate>,
    pub generation: u64,
    pub accepted_generation: Option<u64>,
    pub result_generation: u64,
    pub loading: bool,
}
impl Selection {
    pub fn invalidate_result(&mut self) { self.result_generation = self.result_generation.wrapping_add(1); }
    pub fn begin_load(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.accepted_generation = None;
        self.refs.clear(); self.source_matches.clear(); self.target_matches.clear();
        self.source = None; self.target = None;
        self.loading = true;
        self.invalidate_result();
        self.generation
    }
    pub fn accepts(&self, generation: u64, project: i64) -> bool {
        self.generation == generation && self.project.as_ref().map(|p| p.id) == Some(project)
    }
    pub fn complete(&mut self, generation: u64, project: i64, refs: Vec<Candidate>) -> bool {
        if !self.accepts(generation, project) { return false; }
        self.refs = refs; self.accepted_generation = Some(generation); self.loading = false; true
    }
    pub fn fail(&mut self, generation: u64, project: i64) -> bool {
        if !self.accepts(generation, project) { return false; }
        self.loading = false; self.accepted_generation = None; true
    }
    pub fn filter_projects(&mut self, projects: Vec<ProjectChoice>, query: &str) {
        let q = query.trim().to_lowercase();
        self.project_matches = projects.into_iter().filter(|p| p.name.to_lowercase().contains(&q) || p.path.to_lowercase().contains(&q) || p.id.to_string().contains(&q)).collect();
    }
    pub fn filter_branches(&mut self, local_source: bool, remote_target: bool, source_query: &str, target_query: &str) {
        let sq = source_query.trim().to_lowercase();
        let tq = target_query.trim().to_lowercase();
        self.source_matches = self.refs.iter().filter(|r| r.kind == if local_source { RefKind::Local } else { RefKind::Origin } && r.short.to_lowercase().contains(&sq)).cloned().collect();
        self.target_matches = self.refs.iter().filter(|r| r.kind == if remote_target { RefKind::Origin } else { RefKind::Local } && r.short.to_lowercase().contains(&tq)).cloned().collect();
        self.source.take_if(|r| !self.source_matches.contains(r));
        self.target.take_if(|r| !self.target_matches.contains(r));
        self.invalidate_result();
    }
    pub fn selected(&self, source_index: i32, target_index: i32, local: bool, remote: bool) -> Option<(ProjectChoice, Candidate, Candidate)> {
        if self.accepted_generation != Some(self.generation) || self.loading { return None; }
        let source = self.source_matches.get(usize::try_from(source_index).ok()?)?;
        let target = self.target_matches.get(usize::try_from(target_index).ok()?)?;
        if self.source.as_ref() != Some(source) || self.target.as_ref() != Some(target)
            || source.kind != if local { RefKind::Local } else { RefKind::Origin }
            || target.kind != if remote { RefKind::Origin } else { RefKind::Local } { return None; }
        Some((self.project.clone()?, source.clone(), target.clone()))
    }
    #[allow(dead_code)]
    pub fn quick(&self) -> Option<(ProjectChoice, Candidate, Candidate)> {
        if self.accepted_generation != Some(self.generation) || self.loading { return None; }
        let source = self.refs.iter().find(|r| r.kind == RefKind::Origin && r.short == "develop")?;
        let target = self.refs.iter().find(|r| r.kind == RefKind::Origin && r.short == "master")?;
        Some((self.project.clone()?, source.clone(), target.clone()))
    }
    /// 快捷合并预设自动识别：优先远端 origin/develop → origin/master，
    /// 其次 origin/develop → origin/main，再次本地 develop → master / main。
    /// 返回 (project, source, target, use_local_source, remote_baseline)。
    pub fn quick_pair(&self) -> Option<(ProjectChoice, Candidate, Candidate, bool, bool)> {
        if self.accepted_generation != Some(self.generation) || self.loading { return None; }
        let project = self.project.clone()?;
        let find = |kind: RefKind, name: &str| {
            self.refs.iter().find(|r| r.kind == kind && r.short == name).cloned()
        };
        for (src_kind, tgt_kind, use_local, remote_base) in [
            (RefKind::Origin, RefKind::Origin, false, true),
            (RefKind::Local, RefKind::Local, true, false),
        ] {
            if let Some(src) = find(src_kind, "develop") {
                for tgt_name in ["master", "main"] {
                    if let Some(tgt) = find(tgt_kind, tgt_name) {
                        return Some((project, src, tgt, use_local, remote_base));
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn project(id: i64) -> ProjectChoice { ProjectChoice { id, name: "same".into(), path: format!("C:/{id}") } }

    #[test]
    fn batch_uses_common_typed_refs_and_rejects_old_membership_results() {
        let mut batch = BatchSelection::default();
        let old = batch.begin_load(vec![project(9)]);
        let current = batch.begin_load(vec![project(1), project(2)]);
        assert!(!batch.complete(old, vec![]));
        let first = parse_refs(b"refs/heads/feature/topic\0\nrefs/remotes/origin/feature/topic\0\nrefs/remotes/origin/main\0\nrefs/remotes/origin/master\0\n").unwrap();
        let second = parse_refs(b"refs/heads/feature/topic\0\nrefs/remotes/origin/feature/topic\0\nrefs/remotes/origin/main\0\nrefs/remotes/origin/Feature/topic\0\n").unwrap();
        assert!(batch.complete(current, common_refs([first, second])));
        assert_eq!(batch.matches(RefKind::Origin, " FEATURE/ ").len(), 1);
        assert_eq!(batch.matches(RefKind::Origin, "").len(), 2);
        assert_eq!(batch.matches(RefKind::Local, "").len(), 1);
        batch.source = batch.matches(RefKind::Origin, "feature/").first().cloned();
        batch.target = batch.matches(RefKind::Origin, "main").first().cloned();
        assert_eq!(batch.selected(RefKind::Origin, RefKind::Origin), Some(("feature/topic", "main")));
        assert_eq!(batch.selected(RefKind::Local, RefKind::Origin), None);
        batch.begin_load(vec![project(2)]);
        assert_eq!(batch.selected(RefKind::Origin, RefKind::Origin), None);
    }
    #[test]
    fn refs_are_typed_and_symbolic_refs_are_excluded() {
        let refs = parse_refs(b"refs/heads/origin/topic\0\nrefs/remotes/origin/topic\0\nrefs/remotes/origin/HEAD\0refs/remotes/origin/main\nrefs/remotes/other/topic\0\n").unwrap();
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].short, "origin/topic");
        assert_eq!(refs[0].kind, RefKind::Local);
        assert_eq!(refs[1].short, "topic");
        assert!(parse_refs(b"refs/remotes/origin/HEAD\n").is_err());
        assert!(parse_refs(b"\xff\0\n").is_err());
    }
    #[test]
    fn stale_load_and_indices_are_rejected() {
        let mut s = Selection::default();
        s.project = Some(project(1)); let old = s.begin_load();
        s.project = Some(project(2)); let current = s.begin_load();
        assert!(!s.complete(old, 1, vec![]));
        let refs = parse_refs(b"refs/heads/a\0\nrefs/remotes/origin/a\0\nrefs/remotes/origin/b\0\n").unwrap();
        assert!(s.complete(current, 2, refs));
        s.filter_branches(true, true, "", "");
        s.source = s.source_matches.first().cloned(); s.target = s.target_matches.get(1).cloned();
        assert!(s.selected(0, 1, true, true).is_some());
        assert!(s.selected(-1, 1, true, true).is_none());
        assert!(s.selected(0, 0, true, true).is_none());
        assert!(s.selected(0, 1, false, true).is_none());
        s.begin_load(); assert!(s.selected(0, 1, true, true).is_none());
    }
    #[test]
    fn duplicate_names_disambiguate_and_search_does_not_change_commit() {
        let mut s = Selection::default(); s.project = Some(project(1));
        s.filter_projects(vec![project(1), project(2)], "c:/2");
        assert_eq!(s.project.as_ref().unwrap().id, 1);
        assert_eq!(s.project_matches[0].id, 2);
        assert_ne!(project(1).label(), project(2).label());
    }
    #[test]
    fn quick_requires_loaded_origin_preset() {
        let mut s = Selection::default(); s.project = Some(project(1)); let g = s.begin_load();
        assert!(s.quick().is_none());
        s.complete(g, 1, parse_refs(b"refs/heads/develop\0\nrefs/remotes/origin/develop\0\nrefs/remotes/origin/master\0\n").unwrap());
        assert_eq!(s.quick().unwrap().1.full_ref, "refs/remotes/origin/develop");
    }
    #[test]
    fn quick_pair_falls_back_to_main_and_local() {
        let mut s = Selection::default();
        s.project = Some(project(1));
        let g = s.begin_load();
        s.complete(g, 1, parse_refs(b"refs/remotes/origin/develop\0\nrefs/remotes/origin/main\0\n").unwrap());
        let (_p, src, tgt, use_local, remote_base) = s.quick_pair().unwrap();
        assert_eq!(src.short, "develop");
        assert_eq!(tgt.short, "main");
        assert!(!use_local);
        assert!(remote_base);

        let g2 = s.begin_load();
        s.complete(g2, 1, parse_refs(b"refs/heads/develop\0\nrefs/heads/main\0\n").unwrap());
        let (_p2, src2, tgt2, use_local2, remote_base2) = s.quick_pair().unwrap();
        assert_eq!(src2.short, "develop");
        assert_eq!(tgt2.short, "main");
        assert!(use_local2);
        assert!(!remote_base2);
    }
    #[test]
    fn clearing_search_reindexes_chosen_branch_without_losing_other_selection() {
        let mut s = Selection::default(); s.project = Some(project(1)); let g = s.begin_load();
        s.complete(g, 1, parse_refs(
            b"refs/heads/main\0\nrefs/heads/topic\0\nrefs/remotes/origin/main\0\nrefs/remotes/origin/master\0\n").unwrap());
        s.filter_branches(true, true, "topic", "");
        s.source = s.source_matches.first().cloned();
        s.filter_branches(true, true, "", "master");
        assert_eq!(s.source.as_ref().unwrap().short, "topic");
        s.target = s.target_matches.first().cloned();
        s.filter_branches(true, true, "", "");
        let (_, source, target) = s.selected(1, 1, true, true).unwrap();
        assert_eq!((source.short.as_str(), target.short.as_str()), ("topic", "master"));
    }
    #[test]
    fn fail_clears_loading_and_result_generation_tracks_changes() {
        let mut s = Selection::default();
        s.project = Some(project(1));
        let g1 = s.begin_load();
        let rg1 = s.result_generation;
        assert!(s.loading);
        assert!(s.fail(g1, 1));
        assert!(!s.loading);
        assert_eq!(s.accepted_generation, None);
        assert!(s.quick().is_none());

        let g2 = s.begin_load();
        assert!(!s.fail(g1, 1));
        assert!(s.complete(g2, 1, parse_refs(b"refs/heads/a\0\r\nrefs/remotes/origin/b\0\r\n").unwrap()));
        s.filter_branches(true, true, "", "");
        assert_eq!(s.source_matches.len(), 1);
        assert_eq!(s.target_matches.len(), 1);
        assert_ne!(s.result_generation, rg1);
        let rg2 = s.result_generation;
        s.invalidate_result();
        assert_ne!(s.result_generation, rg2);
    }
    #[test]
    fn read_candidates_distinguishes_local_origin_branch_and_excludes_symref() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("gfm-sel-test-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let git_exe = crate::git::locate_git("").expect("git located");
        let run = |args: &[&str]| {
            let out = std::process::Command::new(&git_exe).args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "--initial-branch=main"]);
        run(&["config", "user.name", "Tester"]);
        run(&["config", "user.email", "tester@example.com"]);
        std::fs::write(dir.join("f.txt"), "hi\n").unwrap();
        run(&["add", "f.txt"]);
        run(&["commit", "-m", "init"]);
        run(&["branch", "origin/main", "main"]);
        run(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        run(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main"]);

        let runner = GitRunner::detect(git_exe).expect("git detect");
        let refs = read_candidates(&runner, &dir).expect("read_candidates");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(refs.iter().any(|c| c.kind == RefKind::Local && c.short == "main" && c.label() == "main  (本地)"));
        assert!(refs.iter().any(|c| c.kind == RefKind::Local && c.short == "origin/main" && c.label() == "origin/main  (本地)"));
        assert!(refs.iter().any(|c| c.kind == RefKind::Origin && c.short == "main" && c.label() == "main  (origin)"));
        assert!(!refs.iter().any(|c| c.short == "HEAD"));
    }
}
