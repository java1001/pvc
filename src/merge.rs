//! Three-way merge: base (common ancestor) + local (ours) + remote/other branch (theirs)
use crate::store::{Entry, MergeState, Repo, Tree};
use anyhow::Result;
use similar::TextMerge;
use std::collections::BTreeSet;

pub struct Conflict {
    pub path: String,
    pub reason: &'static str,
}

fn is_text(d: &[u8]) -> bool {
    !d.iter().take(8000).any(|&b| b == 0) && std::str::from_utf8(d).is_ok()
}

/// Merge three file trees. Returns the merged tree and a list of conflicts.
/// Conflicting text files are written with <<<<<<< ======= >>>>>>> markers.
pub fn merge_trees(repo: &Repo, base: &Tree, ours: &Tree, theirs: &Tree, label: &str) -> Result<(Tree, Vec<Conflict>)> {
    let mut out = Tree::new();
    let mut conflicts = vec![];
    let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();

    for p in paths {
        let (b, o, t) = (base.get(p), ours.get(p), theirs.get(p));
        let pick = |e: Option<&Entry>, out: &mut Tree| {
            if let Some(e) = e {
                out.insert(p.clone(), e.clone());
            }
        };
        // only one side changed (or both made the same change) -> take it
        if o == t || t == b {
            pick(o, &mut out);
            continue;
        }
        if o == b {
            pick(t, &mut out);
            continue;
        }
        // both sides changed, differently
        match (o, t) {
            (Some(o), Some(t)) if o.hash == t.hash => {
                // only the exec bit differs: take the side that changed it relative to base
                let exec = if b.map(|b| b.exec) != Some(o.exec) { o.exec } else { t.exec };
                out.insert(p.clone(), Entry { hash: o.hash.clone(), exec });
            }
            (Some(e), None) | (None, Some(e)) => {
                // deleted on one side, modified on the other -> keep the modified version, report a conflict
                out.insert(p.clone(), e.clone());
                conflicts.push(Conflict { path: p.clone(), reason: "deleted on one side, modified on the other (kept the modified version)" });
            }
            (Some(o), Some(t)) => {
                let od = repo.read_obj(&o.hash)?;
                let td = repo.read_obj(&t.hash)?;
                let bd = match b {
                    Some(b) => repo.read_obj(&b.hash)?,
                    None => vec![], // both sides added the file
                };
                let exec = if b.map(|b| b.exec) != Some(o.exec) { o.exec } else { t.exec };
                if !(is_text(&od) && is_text(&td) && is_text(&bd)) {
                    out.insert(p.clone(), o.clone());
                    conflicts.push(Conflict { path: p.clone(), reason: "binary file changed on both sides (kept the local version)" });
                    continue;
                }
                let (bs, os, ts) = (String::from_utf8_lossy(&bd), String::from_utf8_lossy(&od), String::from_utf8_lossy(&td));
                let mut m = TextMerge::from_lines(bs.as_ref(), os.as_ref(), ts.as_ref());
                m.labels("base", "local", label);
                let merged = m.to_string();
                let hash = repo.write_obj(merged.as_bytes())?;
                if m.is_conflicted() {
                    conflicts.push(Conflict { path: p.clone(), reason: "both sides changed the same lines" });
                }
                out.insert(p.clone(), Entry { hash, exec });
            }
            (None, None) => {}
        }
    }
    Ok((out, conflicts))
}

pub enum Outcome {
    UpToDate,
    FastForward(String),
    Merged(String),
    Conflicts(Vec<Conflict>),
}

/// Merge `theirs` into the current branch. The working tree must be clean.
pub fn merge_into_head(repo: &Repo, theirs: &str, label: &str) -> Result<Outcome> {
    let branch = repo.head_branch()?;
    let ours = repo.get_ref(&branch)?;
    let ot = repo.tree_of(&ours)?;
    let Some(ours) = ours else {
        repo.checkout_commit(&None, theirs)?;
        repo.set_ref(&branch, theirs)?;
        return Ok(Outcome::FastForward(theirs.into()));
    };
    if ours == theirs || repo.is_ancestor(theirs, &ours)? {
        return Ok(Outcome::UpToDate);
    }
    let tt = repo.tree_of(&Some(theirs.to_string()))?;
    if repo.is_ancestor(&ours, theirs)? {
        repo.checkout_commit(&Some(ours.clone()), theirs)?;
        repo.set_ref(&branch, theirs)?;
        return Ok(Outcome::FastForward(theirs.into()));
    }
    // a three-way merge rewrites many files: require a clean working tree
    if !repo.is_clean()? {
        anyhow::bail!("both sides changed and you have uncommitted changes — commit them first, then pull again");
    }
    let base = repo.merge_base(&ours, theirs)?;
    let bt = repo.tree_of(&base)?;
    let (merged, conflicts) = merge_trees(repo, &bt, &ot, &tt, label)?;
    repo.checkout(&ot, &merged)?;
    if conflicts.is_empty() {
        let h = repo.write_commit(Some(ours), Some(theirs.into()), &format!("merge {label}"), merged)?;
        repo.set_ref(&branch, &h)?;
        Ok(Outcome::Merged(h))
    } else {
        repo.set_merge_state(&MergeState {
            theirs: theirs.into(),
            label: label.into(),
            conflicts: conflicts.iter().map(|c| c.path.clone()).collect(),
            revert: false,
        })?;
        Ok(Outcome::Conflicts(conflicts))
    }
}

pub enum RevertOutcome {
    Nothing,
    Done(String),
    Conflicts(Vec<Conflict>),
}

/// Undo the changes made by commit `target`, as a new commit on top of HEAD
/// (a three-way merge with base = target, theirs = target's parent)
pub fn revert_commit(repo: &Repo, target: &str, message: Option<&str>) -> Result<RevertOutcome> {
    repo.ensure_not_merging()?;
    if !repo.is_clean()? {
        anyhow::bail!("you have uncommitted changes — commit them first");
    }
    let branch = repo.head_branch()?;
    let head = repo.get_ref(&branch)?.ok_or_else(|| anyhow::anyhow!("no commits yet"))?;
    if !repo.is_ancestor(target, &head)? {
        anyhow::bail!("{} is not part of the current branch's history", &target[..12]);
    }
    let c = repo.read_commit(target)?;
    let base = repo.tree_of(&Some(target.to_string()))?;
    let undo = repo.tree_of(&c.parent)?;
    let ours = repo.tree_of(&Some(head.clone()))?;
    let label = format!("revert-{}", &target[..8]);
    let (merged, conflicts) = merge_trees(repo, &base, &ours, &undo, &label)?;
    let msg = message.map(|m| m.to_string()).unwrap_or_else(|| format!("Revert \"{}\" ({})", c.message, &target[..12]));
    if !conflicts.is_empty() {
        repo.checkout(&ours, &merged)?;
        repo.set_merge_state(&MergeState { theirs: target.into(), label, conflicts: conflicts.iter().map(|c| c.path.clone()).collect(), revert: true })?;
        return Ok(RevertOutcome::Conflicts(conflicts));
    }
    if merged == ours {
        return Ok(RevertOutcome::Nothing);
    }
    let h = repo.write_commit(Some(head.clone()), None, &msg, merged)?;
    repo.checkout_commit(&Some(head), &h)?;
    repo.set_ref(&branch, &h)?;
    Ok(RevertOutcome::Done(h))
}

/// Make the files (all, or only `paths`) match commit `target`, as a new commit on top of HEAD
pub fn revert_to(repo: &Repo, target: &str, paths: &[String], message: Option<&str>) -> Result<Option<String>> {
    repo.ensure_not_merging()?;
    let branch = repo.head_branch()?;
    let head = repo.get_ref(&branch)?.ok_or_else(|| anyhow::anyhow!("no commits yet"))?;
    let old = repo.tree_of(&Some(target.to_string()))?;
    let cur = repo.tree_of(&Some(head.clone()))?;
    let mut tree = if paths.is_empty() { old.clone() } else { cur.clone() };
    for arg in paths {
        let p = repo.repo_path(arg)?;
        let hit = |k: &String| p.is_empty() || k == &p || k.starts_with(&format!("{p}/"));
        if !cur.keys().any(hit) && !old.keys().any(hit) {
            anyhow::bail!("{} exists neither now nor in {}", crate::store::clean(arg), &target[..12]);
        }
        tree.retain(|k, _| !hit(k));
        for (k, e) in old.iter().filter(|(k, _)| hit(k)) {
            tree.insert(k.clone(), e.clone());
        }
    }
    if tree == cur {
        return Ok(None);
    }
    let t = repo.read_commit(target)?;
    let msg = message.map(|m| m.to_string()).unwrap_or_else(|| {
        if paths.is_empty() {
            format!("Revert to {} (\"{}\")", &target[..12], t.message)
        } else {
            format!("Restore {} from {}", paths.join(", "), &target[..12])
        }
    });
    let h = repo.write_commit(Some(head.clone()), None, &msg, tree)?;
    // refuses (and leaves HEAD alone) if it would overwrite uncommitted local edits
    repo.checkout_commit(&Some(head), &h)?;
    repo.set_ref(&branch, &h)?;
    Ok(Some(h))
}

/// Abort an unfinished merge: restore the working tree to the current commit
pub fn abort(repo: &Repo) -> Result<()> {
    if repo.merge_state()?.is_none() {
        anyhow::bail!("no merge or revert in progress");
    }
    let head = repo.tree_of(&repo.get_ref(&repo.head_branch()?)?)?;
    repo.checkout(&repo.scan(false)?, &head)?;
    repo.clear_merge_state();
    Ok(())
}

pub fn print(o: &Outcome, label: &str) {
    match o {
        Outcome::UpToDate => println!("Already up to date."),
        Outcome::FastForward(h) => println!("Fast-forward -> {}", &h[..12]),
        Outcome::Merged(h) => println!("Merged {label} automatically -> {} (no conflicts)", &h[..12]),
        Outcome::Conflicts(cs) => {
            println!("Merging {label}: {} conflict(s):", cs.len());
            for c in cs {
                println!("  ! {}  — {}", crate::store::clean(&c.path), c.reason);
            }
            println!("\nResolve the <<<<<<< local / ======= / >>>>>>> {label} sections, then:");
            println!("  pvc commit -m \"merge\"     (finish)");
            println!("  pvc merge --abort         (cancel and restore the pre-merge state)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct T {
        d: std::path::PathBuf,
        r: Repo,
    }
    impl T {
        fn new(name: &str) -> T {
            let d = std::env::temp_dir().join(format!("pvcrev-{name}-{}", std::process::id()));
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
        fn commit(&self, m: &str) -> String {
            self.r.commit(m).unwrap().unwrap()
        }
        fn head(&self) -> String {
            self.r.get_ref("main").unwrap().unwrap()
        }
    }
    impl Drop for T {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.d);
        }
    }

    #[test]
    fn revert_one_commit_keeps_later_ones() {
        let t = T::new("one");
        t.w("a.txt", "line1\nline2\nline3\n");
        let _c1 = t.commit("c1");
        t.w("a.txt", "line1 CHANGED\nline2\nline3\n");
        t.w("b.txt", "b");
        let c2 = t.commit("c2");
        t.w("c.txt", "c");
        let c3 = t.commit("c3");
        let RevertOutcome::Done(h) = revert_commit(&t.r, &c2, None).unwrap() else { panic!() };
        assert_eq!(t.rd("a.txt").unwrap(), "line1\nline2\nline3\n");
        assert_eq!(t.rd("b.txt"), None);
        assert_eq!(t.rd("c.txt").unwrap(), "c", "later commit kept");
        let cm = t.r.read_commit(&h).unwrap();
        assert_eq!((cm.parent.as_deref(), cm.merge.as_deref()), (Some(c3.as_str()), None));
        assert!(cm.message.starts_with("Revert \"c2\""));
        assert!(t.r.is_clean().unwrap());
        // reverting the revert brings c2 back
        let RevertOutcome::Done(_) = revert_commit(&t.r, &h, None).unwrap() else { panic!() };
        assert_eq!(t.rd("b.txt").unwrap(), "b");
        assert!(matches!(revert_commit(&t.r, &h, None).unwrap(), RevertOutcome::Nothing));
    }

    #[test]
    fn revert_conflict_then_resolve_makes_single_parent_commit() {
        let t = T::new("conflict");
        t.w("a.txt", "v1\n");
        t.commit("c1");
        t.w("a.txt", "v2\n");
        let c2 = t.commit("c2");
        t.w("a.txt", "v3\n");
        let c3 = t.commit("c3");
        let RevertOutcome::Conflicts(cs) = revert_commit(&t.r, &c2, None).unwrap() else { panic!() };
        assert_eq!(cs.len(), 1);
        assert!(t.rd("a.txt").unwrap().contains("<<<<<<<"));
        assert!(t.r.commit("too early").is_err(), "markers must be resolved first");
        t.w("a.txt", "v1 and v3\n");
        let h = t.commit("revert c2 by hand");
        let cm = t.r.read_commit(&h).unwrap();
        assert_eq!((cm.parent.as_deref(), cm.merge.as_deref()), (Some(c3.as_str()), None));
        // abort path
        t.w("a.txt", "v4\n");
        t.commit("c5");
        let RevertOutcome::Conflicts(_) = revert_commit(&t.r, &c2, None).unwrap() else { panic!() };
        abort(&t.r).unwrap();
        assert_eq!(t.rd("a.txt").unwrap(), "v4\n");
        assert!(t.r.merge_state().unwrap().is_none());
    }

    #[test]
    fn revert_to_version_whole_tree_and_single_path() {
        let t = T::new("to");
        fs::create_dir_all(t.d.join("src")).unwrap();
        t.w("a.txt", "a1");
        t.w("src/x.rs", "x1");
        let c1 = t.commit("c1");
        t.w("a.txt", "a2");
        t.w("src/x.rs", "x2");
        t.w("src/y.rs", "y");
        t.commit("c2");
        let c2b = t.head();
        // only one file
        let h = revert_to(&t.r, &c1, &[t.d.join("a.txt").to_string_lossy().to_string()], None).unwrap().unwrap();
        assert_eq!((t.rd("a.txt").unwrap(), t.rd("src/x.rs").unwrap()), ("a1".into(), "x2".into()));
        assert_eq!(t.r.read_commit(&h).unwrap().parent.as_deref(), Some(c2b.as_str()));
        // a directory: x.rs back to x1, y.rs (absent in c1) removed
        revert_to(&t.r, &c1, &[t.d.join("src").to_string_lossy().to_string()], None).unwrap().unwrap();
        assert_eq!(t.rd("src/x.rs").unwrap(), "x1");
        assert_eq!(t.rd("src/y.rs"), None);
        assert!(revert_to(&t.r, &c1, &[], None).unwrap().is_none(), "already matches c1");
        // whole tree, refusing to clobber an uncommitted edit
        t.w("a.txt", "a3");
        t.commit("c3");
        let before = t.head();
        t.w("a.txt", "uncommitted edit");
        assert!(revert_to(&t.r, &c1, &[], None).is_err());
        assert_eq!(t.head(), before, "HEAD unchanged when refused");
        assert_eq!(t.rd("a.txt").unwrap(), "uncommitted edit");
        t.w("a.txt", "a3");
        revert_to(&t.r, &c1, &[], None).unwrap().unwrap();
        assert_eq!(t.r.tree_of(&Some(t.head())).unwrap(), t.r.tree_of(&Some(c1)).unwrap());
        assert!(t.r.is_clean().unwrap());
    }
}
