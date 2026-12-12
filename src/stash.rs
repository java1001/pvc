//! `pvc stash`: put uncommitted changes aside and bring them back later.
//!
//! A stash is a local-only commit whose parent is the HEAD it was made on and whose tree is
//! the working directory at that moment. The list lives in `.pvc/stash.json` (newest first);
//! stash commits are not referenced by any branch, so they are never pushed.
use crate::merge::{Conflict, merge_trees};
use crate::store::Repo;
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub commit: String,
    pub branch: String,
    pub message: String,
    pub time: u64,
}

fn path(repo: &Repo) -> std::path::PathBuf {
    repo.dir().join("stash.json")
}

pub fn list(repo: &Repo) -> Result<Vec<Entry>> {
    match fs::read(path(repo)) {
        Ok(d) => Ok(serde_json::from_slice(&d)?),
        Err(_) => Ok(Vec::new()),
    }
}

fn save_list(repo: &Repo, l: &[Entry]) -> Result<()> {
    Ok(fs::write(path(repo), serde_json::to_vec_pretty(l)?)?)
}

/// Save the working directory's changes and restore it to HEAD. Returns None if nothing changed.
pub fn save(repo: &Repo, message: Option<&str>) -> Result<Option<Entry>> {
    repo.ensure_not_merging()?;
    let branch = repo.head_branch()?;
    let head = repo.get_ref(&branch)?.ok_or_else(|| anyhow!("nothing committed yet — make a first commit before stashing"))?;
    let head_tree = repo.tree_of(&Some(head.clone()))?;
    let work = repo.scan(true)?;
    if work == head_tree {
        return Ok(None);
    }
    let msg = message.map(|m| m.to_string()).unwrap_or_else(|| {
        let c = repo.read_commit(&head).map(|c| c.message).unwrap_or_default();
        format!("WIP on {branch}: {} {c}", &head[..8])
    });
    let commit = repo.write_commit(Some(head), None, &msg, work.clone())?;
    let e = Entry {
        commit,
        branch,
        message: msg,
        time: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs(),
    };
    let mut l = list(repo)?;
    l.insert(0, e.clone());
    save_list(repo, &l)?;
    // only after the stash is safely recorded: put the files back to HEAD
    repo.checkout(&work, &head_tree)?;
    Ok(Some(e))
}

fn get(repo: &Repo, n: usize) -> Result<Entry> {
    list(repo)?.get(n).cloned().ok_or_else(|| anyhow!("no stash@{{{n}}} (see `pvc stash list`)"))
}

/// Re-apply stash `n` on top of the current HEAD (three-way merge). With `drop`, the stash is
/// removed only if it applied without conflicts.
pub fn apply(repo: &Repo, n: usize, drop: bool) -> Result<Vec<Conflict>> {
    repo.ensure_not_merging()?;
    if !repo.is_clean()? {
        bail!("you have uncommitted changes — commit or stash them first");
    }
    let e = get(repo, n)?;
    let sc = repo.read_commit(&e.commit)?;
    let base = repo.tree_of(&sc.parent)?;
    let theirs = repo.tree_of(&Some(e.commit.clone()))?;
    let ours = repo.tree_of(&repo.get_ref(&repo.head_branch()?)?)?;
    let (merged, conflicts) = merge_trees(repo, &base, &ours, &theirs, &format!("stash@{{{n}}}"))?;
    repo.checkout(&ours, &merged)?;
    if drop && conflicts.is_empty() {
        remove(repo, n)?;
    }
    Ok(conflicts)
}

pub fn remove(repo: &Repo, n: usize) -> Result<Entry> {
    let mut l = list(repo)?;
    if n >= l.len() {
        bail!("no stash@{{{n}}} (see `pvc stash list`)");
    }
    let e = l.remove(n);
    save_list(repo, &l)?;
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        d: std::path::PathBuf,
        r: Repo,
    }
    impl T {
        fn new(name: &str) -> T {
            let d = std::env::temp_dir().join(format!("pvcstash-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            let r = Repo::init(&d).unwrap();
            T { d, r }
        }
        fn w(&self, p: &str, c: &str) {
            fs::write(self.d.join(p), c).unwrap();
        }
        fn rd(&self, p: &str) -> Option<String> {
            fs::read_to_string(self.d.join(p)).ok()
        }
    }
    impl Drop for T {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.d);
        }
    }

    #[test]
    fn save_restores_head_and_pop_brings_changes_back() {
        let t = T::new("basic");
        t.w("a.txt", "a1\n");
        t.w("gone.txt", "g");
        t.r.commit("c1").unwrap();
        assert!(save(&t.r, None).unwrap().is_none(), "nothing to stash");
        t.w("a.txt", "a1 edited\n");
        t.w("new.txt", "n");
        fs::remove_file(t.d.join("gone.txt")).unwrap();
        let e = save(&t.r, Some("wip")).unwrap().unwrap();
        assert_eq!(e.message, "wip");
        assert!(t.r.is_clean().unwrap());
        assert_eq!(t.rd("a.txt").unwrap(), "a1\n");
        assert_eq!(t.rd("new.txt"), None);
        assert_eq!(t.rd("gone.txt").unwrap(), "g");
        assert_eq!(list(&t.r).unwrap().len(), 1);
        // stash commits are not on any branch
        assert!(!t.r.all_commits().unwrap().contains(&e.commit));
        assert!(apply(&t.r, 0, true).unwrap().is_empty());
        assert_eq!(t.rd("a.txt").unwrap(), "a1 edited\n");
        assert_eq!(t.rd("new.txt").unwrap(), "n");
        assert_eq!(t.rd("gone.txt"), None);
        assert!(list(&t.r).unwrap().is_empty());
    }

    #[test]
    fn pop_onto_newer_commit_merges_and_conflict_keeps_stash() {
        let t = T::new("merge");
        t.w("a.txt", "1\n2\n3\n4\n5\n");
        t.r.commit("c1").unwrap();
        // stash an edit to line 1
        t.w("a.txt", "1 stashed\n2\n3\n4\n5\n");
        save(&t.r, None).unwrap().unwrap();
        // meanwhile, commit an edit to line 5
        t.w("a.txt", "1\n2\n3\n4\n5 committed\n");
        t.r.commit("c2").unwrap();
        assert!(apply(&t.r, 0, true).unwrap().is_empty());
        assert_eq!(t.rd("a.txt").unwrap(), "1 stashed\n2\n3\n4\n5 committed\n");
        // now a conflicting one
        t.r.commit("c3").unwrap();
        t.w("a.txt", "X\n2\n3\n4\n5 committed\n");
        save(&t.r, None).unwrap().unwrap();
        t.w("a.txt", "Y\n2\n3\n4\n5 committed\n");
        t.r.commit("c4").unwrap();
        let cs = apply(&t.r, 0, true).unwrap();
        assert_eq!(cs.len(), 1);
        assert!(t.rd("a.txt").unwrap().contains("<<<<<<<"));
        assert_eq!(list(&t.r).unwrap().len(), 1, "kept after conflict");
        // refuses to apply on top of uncommitted changes; drop works
        assert!(apply(&t.r, 0, false).is_err());
        remove(&t.r, 0).unwrap();
        assert!(remove(&t.r, 0).is_err());
    }
}
