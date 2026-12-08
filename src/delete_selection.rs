//! Generation-bound branch selection for the deletion page; never shared with merge state.

#[derive(Default)]
pub(crate) struct DeleteSelection {
    pub generation: u64,
    pub revision: u64,
    pub loaded: Option<u64>,
    pub candidates: Vec<(String, usize)>,
    pub matches: Vec<(String, usize)>,
    pub branch: Option<String>,
    pub reviewed: Option<u64>,
}

impl DeleteSelection {
    pub fn begin_load(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.loaded = None;
        self.candidates.clear();
        self.matches.clear();
        self.invalidate();
        self.generation
    }
    pub fn complete(&mut self, generation: u64, branches: Vec<(String, usize)>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.candidates = branches;
        self.matches = self.candidates.clone();
        self.loaded = Some(generation);
        true
    }
    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.branch = None;
        self.reviewed = None;
    }
    pub fn query(&mut self, query: &str) {
        self.invalidate();
        let q = query.trim().to_lowercase();
        self.matches = self
            .candidates
            .iter()
            .filter(|(name, _)| name.to_lowercase().contains(&q))
            .cloned()
            .collect();
    }
    pub fn choose(&mut self, index: i32) -> bool {
        self.invalidate();
        if self.loaded != Some(self.generation) {
            return false;
        }
        self.branch = usize::try_from(index)
            .ok()
            .and_then(|i| self.matches.get(i))
            .map(|(name, _)| name.clone());
        self.branch.is_some()
    }
    pub fn review(&mut self, revision: u64) -> bool {
        if revision != self.revision
            || self.loaded != Some(self.generation)
            || self.branch.is_none()
        {
            return false;
        }
        self.reviewed = Some(revision);
        true
    }
    pub fn can_execute(&self) -> bool {
        self.reviewed == Some(self.revision)
            && self.loaded == Some(self.generation)
            && self.branch.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_project_load_never_replaces_current_branches() {
        let mut s = DeleteSelection::default();
        let old = s.begin_load();
        let current = s.begin_load();
        assert!(!s.complete(old, vec![("stale".into(), 1)]));
        assert!(s.complete(current, vec![("current".into(), 2)]));
        assert_eq!(s.matches, vec![("current".into(), 2)]);
    }

    #[test]
    fn typing_is_not_selection_and_invalidates_review() {
        let mut s = DeleteSelection::default();
        let generation = s.begin_load();
        assert!(s.complete(
            generation,
            vec![("feature/a".into(), 1), ("feature/b".into(), 2)]
        ));
        assert!(s.choose(0));
        assert!(s.review(s.revision));
        assert!(s.can_execute());
        s.query("feature/b");
        assert_eq!(s.branch, None);
        assert!(!s.can_execute());
        assert_eq!(s.matches, vec![("feature/b".into(), 2)]);
        assert!(!s.choose(-1));
        assert!(s.choose(0));
        assert!(!s.can_execute());
    }

    #[test]
    fn old_preflight_cannot_authorize_new_selection() {
        let mut s = DeleteSelection::default();
        let generation = s.begin_load();
        s.complete(
            generation,
            vec![("feature/a".into(), 1), ("feature/b".into(), 1)],
        );
        assert!(s.choose(0));
        let old_revision = s.revision;
        assert!(s.choose(1));
        assert!(!s.review(old_revision));
        assert!(!s.can_execute());
        assert!(s.review(s.revision));
        s.begin_load();
        assert!(!s.can_execute());
        assert!(!s.choose(0));
    }
}
