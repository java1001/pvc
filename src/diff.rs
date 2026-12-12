//! `pvc diff` — compare two versions (commit / working tree / remote)
use crate::store::{Repo, Tree, safe_path};
use anyhow::Result;
use similar::{ChangeTag, TextDiff};
use std::collections::BTreeSet;
use std::io::IsTerminal;

/// One side of a comparison
pub enum Side {
    Commit(Tree),
    Work(Tree), // working tree: contents are read from disk
}

impl Side {
    fn tree(&self) -> &Tree {
        match self {
            Side::Commit(t) | Side::Work(t) => t,
        }
    }
    fn read(&self, repo: &Repo, path: &str) -> Result<Vec<u8>> {
        match self {
            Side::Commit(t) => repo.read_obj(&t[path].hash),
            Side::Work(_) => Ok(std::fs::read(repo.root.join(safe_path(path)?))?),
        }
    }
}

fn is_binary(d: &[u8]) -> bool {
    d.iter().take(8000).any(|&b| b == 0) || std::str::from_utf8(d).is_err()
}

pub fn run(repo: &Repo, old: &Side, new: &Side, stat: bool, paths: &[String]) -> Result<bool> {
    let color = std::io::stdout().is_terminal();
    let paint = |code: &str, s: &str| if color { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() };
    let (ot, nt) = (old.tree(), new.tree());
    let all: BTreeSet<&String> = ot.keys().chain(nt.keys()).collect();
    let (mut files, mut total_add, mut total_del) = (0, 0, 0);

    for p in all {
        if !paths.is_empty() && !paths.iter().any(|f| p == f || p.starts_with(&format!("{}/", f.trim_end_matches('/')))) {
            continue;
        }
        let (o, n) = (ot.get(p), nt.get(p));
        if o.map(|e| &e.hash) == n.map(|e| &e.hash) {
            if let (Some(o), Some(n)) = (o, n)
                && o.exec != n.exec && !stat {
                    println!("{}", paint("1", &format!("diff {p}")));
                    println!("mode: {} -> {}", if o.exec { 755 } else { 644 }, if n.exec { 755 } else { 644 });
                    files += 1;
                }
            continue;
        }
        files += 1;
        let od = if o.is_some() { old.read(repo, p)? } else { vec![] };
        let nd = if n.is_some() { new.read(repo, p)? } else { vec![] };
        let label = match (o, n) {
            (None, _) => "(new)",
            (_, None) => "(deleted)",
            _ => "",
        };

        if is_binary(&od) || is_binary(&nd) {
            if stat {
                println!(" {p} | binary {label}");
            } else {
                println!("{}", paint("1", &format!("diff {p} {label}")));
                println!("Binary files differ ({} -> {} bytes)", od.len(), nd.len());
            }
            continue;
        }
        let (os, ns) = (String::from_utf8_lossy(&od), String::from_utf8_lossy(&nd));
        let td = TextDiff::from_lines(os.as_ref(), ns.as_ref());
        let (mut add, mut del) = (0, 0);
        for c in td.iter_all_changes() {
            match c.tag() {
                ChangeTag::Insert => add += 1,
                ChangeTag::Delete => del += 1,
                ChangeTag::Equal => {}
            }
        }
        total_add += add;
        total_del += del;

        if stat {
            let bar = format!("{}{}", "+".repeat(add.min(40)), "-".repeat(del.min(40)));
            let bar = bar.replace('+', &paint("32", "+")).replace('-', &paint("31", "-"));
            println!(" {p} | +{add} -{del} {bar} {label}");
            continue;
        }
        println!("{}", paint("1", &format!("diff {p} {label}")));
        let a = if o.is_some() { format!("a/{p}") } else { "/dev/null".into() };
        let b = if n.is_some() { format!("b/{p}") } else { "/dev/null".into() };
        let text = td.unified_diff().context_radius(3).header(&a, &b).to_string();
        for line in text.lines() {
            let line = &crate::store::clean(line);
            if line.starts_with("+++") || line.starts_with("---") {
                println!("{}", paint("1", line));
            } else if line.starts_with('+') {
                println!("{}", paint("32", line));
            } else if line.starts_with('-') {
                println!("{}", paint("31", line));
            } else if line.starts_with("@@") {
                println!("{}", paint("36", line));
            } else {
                println!("{line}");
            }
        }
    }
    if files == 0 {
        println!("No differences.");
    } else {
        println!("\n{files} file(s) changed, {} insertion(s), {} deletion(s)", paint("32", &format!("{total_add}(+)")), paint("31", &format!("{total_del}(-)")));
    }
    Ok(files > 0)
}
