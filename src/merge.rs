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
        })?;
        Ok(Outcome::Conflicts(conflicts))
    }
}

/// Abort an unfinished merge: restore the working tree to the current commit
pub fn abort(repo: &Repo) -> Result<()> {
    if repo.merge_state()?.is_none() {
        anyhow::bail!("no merge in progress");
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
