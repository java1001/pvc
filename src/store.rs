//! Local storage: objects (BLAKE3), commits, branches, checkout.
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const DIR: &str = ".pvc";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub hash: String,
    pub exec: bool,
}

pub type Tree = BTreeMap<String, Entry>;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Commit {
    pub parent: Option<String>,
    /// second parent (merge commits only)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    pub message: String,
    pub time: u64,
    pub tree: Tree,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MergeState {
    pub theirs: String,
    pub label: String,
    pub conflicts: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Token {
    pub token: String, // hex 32 bytes
    pub role: String,  // "rw" | "ro"
}

pub struct Repo {
    pub root: PathBuf,
}

pub fn hash(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

/// Normalize a name for comparison on case-insensitive filesystems (macOS, Windows):
/// lowercase, drop Unicode default-ignorable characters (HFS+ ignores them), trim trailing dots/spaces (Windows)
fn fold_name(s: &str) -> String {
    let ignorable = |c: char| {
        matches!(c, '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}')
    };
    let f: String = s.chars().filter(|c| !ignorable(*c)).flat_map(|c| c.to_lowercase()).collect();
    f.trim_end_matches(['.', ' ']).to_string()
}

/// A path inside the repo: relative, canonical "a/b/c" form, no "..", no control characters,
/// and no component equal to .pvc or .git (including case/Unicode variants)
pub fn safe_path(p: &str) -> Result<PathBuf> {
    if p.is_empty() || p.len() > 4096 {
        bail!("invalid path");
    }
    let mut out = PathBuf::new();
    for comp in p.split('/') {
        let bad_char = comp.chars().any(|c| c.is_control() || c == '\\' || c == ':');
        if comp.is_empty() || comp == "." || comp == ".." || comp.len() > 255 || bad_char {
            bail!("invalid path: {}", clean(p));
        }
        let f = fold_name(comp);
        if f == DIR || f == ".git" || f.is_empty() || f == "." || f == ".." {
            bail!("forbidden path: {}", clean(p));
        }
        out.push(comp);
    }
    // defense in depth: every component must be Normal on the current OS
    if !out.components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("invalid path: {}", clean(p));
    }
    Ok(out)
}

/// Replace control characters (ESC, ...) before printing — prevents terminal escape injection from remote data
pub fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() && c != '\t' { '?' } else { c }).collect()
}

pub fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub fn valid_branch(b: &str) -> Result<()> {
    if b.is_empty()
        || b.len() > 100
        || b.starts_with('.')
        || !b.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c == b'.')
    {
        bail!("invalid branch name: {b}");
    }
    Ok(())
}

impl Repo {
    pub fn find() -> Result<Repo> {
        let mut d = std::env::current_dir()?;
        loop {
            if d.join(DIR).is_dir() {
                return Ok(Repo { root: d });
            }
            if !d.pop() {
                bail!("not a pvc repository. Run `pvc init` or `pvc connect --key=...`");
            }
        }
    }

    pub fn init(root: &Path) -> Result<Repo> {
        let r = Repo { root: root.to_path_buf() };
        if r.dir().exists() {
            bail!("repository already exists");
        }
        fs::create_dir_all(r.dir().join("objects"))?;
        fs::create_dir_all(r.dir().join("refs"))?;
        fs::write(r.dir().join("HEAD"), "main")?;
        let sk = iroh::SecretKey::generate();
        write_private(&r.dir().join("node.key"), &sk.to_bytes())?;
        r.save_tokens(&[])?;
        Ok(r)
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join(DIR)
    }

    // ---------- objects ----------
    fn obj_path(&self, h: &str) -> PathBuf {
        self.dir().join("objects").join(&h[..2]).join(&h[2..])
    }
    pub fn has(&self, h: &str) -> bool {
        valid_hash(h) && self.obj_path(h).exists()
    }
    pub fn read_obj(&self, h: &str) -> Result<Vec<u8>> {
        if !valid_hash(h) {
            bail!("invalid hash");
        }
        fs::read(self.obj_path(h)).with_context(|| format!("missing object {h}"))
    }
    pub fn write_obj(&self, data: &[u8]) -> Result<String> {
        let h = hash(data);
        let p = self.obj_path(&h);
        if !p.exists() {
            fs::create_dir_all(p.parent().unwrap())?;
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            fs::write(&tmp, data)?;
            fs::rename(tmp, &p)?;
        }
        Ok(h)
    }
    /// Store an object received from another machine: the hash must match the content
    pub fn put_verified(&self, h: &str, data: &[u8]) -> Result<()> {
        if !valid_hash(h) || hash(data) != h {
            bail!("object {h} failed hash verification — rejected");
        }
        self.write_obj(data)?;
        Ok(())
    }
    pub fn read_commit(&self, h: &str) -> Result<Commit> {
        let c: Commit = serde_json::from_slice(&self.read_obj(h)?).context("corrupt commit")?;
        for p in c.parent.iter().chain(c.merge.iter()) {
            if !valid_hash(p) {
                bail!("commit has an invalid parent hash");
            }
        }
        for (p, e) in &c.tree {
            safe_path(p)?;
            if !valid_hash(&e.hash) {
                bail!("commit contains an invalid hash");
            }
        }
        Ok(c)
    }

    // ---------- refs ----------
    pub fn head_branch(&self) -> Result<String> {
        Ok(fs::read_to_string(self.dir().join("HEAD"))?.trim().to_string())
    }
    pub fn set_head_branch(&self, b: &str) -> Result<()> {
        valid_branch(b)?;
        Ok(fs::write(self.dir().join("HEAD"), b)?)
    }
    pub fn get_ref(&self, b: &str) -> Result<Option<String>> {
        valid_branch(b)?;
        match fs::read_to_string(self.dir().join("refs").join(b)) {
            Ok(s) => Ok(Some(s.trim().to_string())),
            Err(_) => Ok(None),
        }
    }
    pub fn set_ref(&self, b: &str, h: &str) -> Result<()> {
        valid_branch(b)?;
        Ok(fs::write(self.dir().join("refs").join(b), h)?)
    }
    pub fn tree_of(&self, commit: &Option<String>) -> Result<Tree> {
        match commit {
            Some(h) => Ok(self.read_commit(h)?.tree),
            None => Ok(Tree::new()),
        }
    }

    // ---------- history ----------
    /// Commits reachable from `head` (following both parents), skipping those in `stop`. BFS order, newest first
    pub fn reachable(&self, head: &str, stop: &HashSet<String>) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut seen = HashSet::new();
        let mut q = std::collections::VecDeque::from([head.to_string()]);
        while let Some(h) = q.pop_front() {
            if stop.contains(&h) || !self.has(&h) || !seen.insert(h.clone()) {
                continue;
            }
            let c = self.read_commit(&h)?;
            q.extend(c.parent);
            q.extend(c.merge);
            out.push(h);
            if out.len() > 1_000_000 {
                bail!("history too long");
            }
        }
        Ok(out)
    }

    /// Commits reachable from `head` but not from `stop`
    pub fn history(&self, head: &str, stop: Option<&str>) -> Result<Vec<String>> {
        let stopset = match stop {
            Some(s) => self.reachable(s, &HashSet::new())?.into_iter().collect(),
            None => HashSet::new(),
        };
        self.reachable(head, &stopset)
    }

    /// Nearest common ancestor (the base of a three-way merge)
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        let ra: HashSet<String> = self.history(a, None)?.into_iter().collect();
        Ok(self.history(b, None)?.into_iter().find(|c| ra.contains(c)))
    }

    /// All commits reachable from any branch
    pub fn all_commits(&self) -> Result<Vec<String>> {
        let mut seen = HashSet::new();
        let mut out = vec![];
        for e in fs::read_dir(self.dir().join("refs"))? {
            let name = e?.file_name().to_string_lossy().to_string();
            if let Some(h) = self.get_ref(&name)? {
                for c in self.history(&h, None)? {
                    if seen.insert(c.clone()) {
                        out.push(c);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Resolve a revision: HEAD, a branch name, or a hash prefix (4+ chars), with optional ~N (N commits back)
    pub fn resolve(&self, spec: &str) -> Result<String> {
        let (base, back) = match spec.split_once('~') {
            Some((b, n)) => (b, if n.is_empty() { 1 } else { n.parse::<usize>().map_err(|_| anyhow!("invalid revision syntax: {spec}"))? }),
            None => (spec, 0),
        };
        let mut h = if base == "HEAD" || base.is_empty() {
            self.get_ref(&self.head_branch()?)?.ok_or_else(|| anyhow!("no commits yet"))?
        } else if let Some(h) = valid_branch(base).ok().and_then(|_| self.get_ref(base).ok().flatten()) {
            h
        } else {
            if base.len() < 4 {
                bail!("unknown revision: {spec}");
            }
            let m: Vec<String> = self.all_commits()?.into_iter().filter(|c| c.starts_with(base)).collect();
            match m.len() {
                0 => bail!("unknown revision: {spec}"),
                1 => m[0].clone(),
                _ => bail!("hash prefix {base} is ambiguous — type more characters"),
            }
        };
        for _ in 0..back {
            h = self.read_commit(&h)?.parent.ok_or_else(|| anyhow!("{spec}: goes back past the first commit"))?;
        }
        Ok(h)
    }

    pub fn is_ancestor(&self, anc: &str, desc: &str) -> Result<bool> {
        Ok(self.history(desc, None)?.iter().any(|h| h == anc))
    }

    // ---------- working tree ----------
    pub fn scan(&self, store: bool) -> Result<Tree> {
        let mut tree = Tree::new();
        let walker = ignore::WalkBuilder::new(&self.root)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .add_custom_ignore_filename(".pvcignore")
            .filter_entry(|e| {
                let n = e.file_name();
                n != DIR && n != ".git"
            })
            .build();
        for ent in walker {
            let ent = ent?;
            if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue; // skip directories and symlinks
            }
            let rel = ent.path().strip_prefix(&self.root)?;
            let rel_s = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
            let data = fs::read(ent.path())?;
            let h = if store { self.write_obj(&data)? } else { hash(&data) };
            tree.insert(rel_s, Entry { hash: h, exec: is_exec(ent.path()) });
        }
        Ok(tree)
    }

    pub fn status(&self) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
        let head = self.get_ref(&self.head_branch()?)?;
        let old = self.tree_of(&head)?;
        let new = self.scan(false)?;
        let (mut a, mut m, mut d) = (vec![], vec![], vec![]);
        for (p, e) in &new {
            match old.get(p) {
                None => a.push(p.clone()),
                Some(o) if o != e => m.push(p.clone()),
                _ => {}
            }
        }
        for p in old.keys() {
            if !new.contains_key(p) {
                d.push(p.clone());
            }
        }
        Ok((a, m, d))
    }

    pub fn is_clean(&self) -> Result<bool> {
        let (a, m, d) = self.status()?;
        Ok(a.is_empty() && m.is_empty() && d.is_empty())
    }

    pub fn write_commit(&self, parent: Option<String>, merge: Option<String>, message: &str, tree: Tree) -> Result<String> {
        let c = Commit {
            parent,
            merge,
            message: message.to_string(),
            time: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs(),
            tree,
        };
        self.write_obj(&serde_json::to_vec(&c)?)
    }

    pub fn commit(&self, message: &str) -> Result<Option<String>> {
        let branch = self.head_branch()?;
        let parent = self.get_ref(&branch)?;
        let merging = self.merge_state()?;
        if let Some(m) = &merging {
            // refuse to commit while conflict markers remain
            let left: Vec<&String> = m
                .conflicts
                .iter()
                .filter(|p| {
                    let fp = self.root.join(p.as_str());
                    fs::read(&fp).map(|d| has_markers(&d)).unwrap_or(false)
                })
                .collect();
            if !left.is_empty() {
                bail!("unresolved conflict markers (<<<<<<<) in: {}", left.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "));
            }
        }
        let tree = self.scan(true)?;
        if merging.is_none() && tree == self.tree_of(&parent)? {
            return Ok(None);
        }
        let h = self.write_commit(parent, merging.map(|m| m.theirs), message, tree)?;
        self.set_ref(&branch, &h)?;
        self.clear_merge_state();
        Ok(Some(h))
    }

    // ---------- in-progress merge state ----------
    pub fn merge_state(&self) -> Result<Option<MergeState>> {
        match fs::read(self.dir().join("MERGE")) {
            Ok(d) => Ok(Some(serde_json::from_slice(&d)?)),
            Err(_) => Ok(None),
        }
    }
    pub fn set_merge_state(&self, m: &MergeState) -> Result<()> {
        Ok(fs::write(self.dir().join("MERGE"), serde_json::to_vec(m)?)?)
    }
    pub fn clear_merge_state(&self) {
        let _ = fs::remove_file(self.dir().join("MERGE"));
    }
    pub fn ensure_not_merging(&self) -> Result<()> {
        if self.merge_state()?.is_some() {
            bail!("a merge is in progress — resolve conflicts and `pvc commit -m ...`, or `pvc merge --abort`");
        }
        Ok(())
    }

    /// Absolute path for a repo file, refusing if any parent directory inside the repo is a symlink
    fn target(&self, p: &str) -> Result<PathBuf> {
        let rel = safe_path(p)?;
        let mut cur = self.root.clone();
        let comps: Vec<_> = rel.components().collect();
        for c in &comps[..comps.len() - 1] {
            cur.push(c);
            if let Ok(m) = fs::symlink_metadata(&cur)
                && m.file_type().is_symlink() {
                    bail!("refusing to write through a symlink: {}", clean(p));
                }
        }
        Ok(self.root.join(rel))
    }

    /// Update the working tree from `old` to `new` (only files that differ are written/deleted)
    pub fn checkout(&self, old: &Tree, new: &Tree) -> Result<()> {
        // validate everything up front, before touching any file
        for (p, e) in new {
            self.target(p)?;
            if !self.has(&e.hash) {
                bail!("missing data for file {p}");
            }
        }
        for p in old.keys() {
            if !new.contains_key(p) {
                let Ok(fp) = self.target(p) else { continue };
                let _ = fs::remove_file(&fp);
                remove_empty_parents(&self.root, &fp);
            }
        }
        for (p, e) in new {
            let fp = self.target(p)?;
            if old.get(p) == Some(e) && fp.exists() {
                continue;
            }
            if let Some(parent) = fp.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::symlink_metadata(&fp).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                fs::remove_file(&fp)?;
            }
            fs::write(&fp, self.read_obj(&e.hash)?)?;
            set_exec(&fp, e.exec)?;
        }
        Ok(())
    }

    // ---------- keys ----------
    pub fn secret_key(&self) -> Result<iroh::SecretKey> {
        let b = fs::read(self.dir().join("node.key"))?;
        let arr: [u8; 32] = b.try_into().map_err(|_| anyhow!("corrupt node.key"))?;
        Ok(iroh::SecretKey::from_bytes(&arr))
    }
    pub fn tokens(&self) -> Result<Vec<Token>> {
        Ok(serde_json::from_slice(&fs::read(self.dir().join("tokens.json"))?)?)
    }
    pub fn save_tokens(&self, t: &[Token]) -> Result<()> {
        write_private(&self.dir().join("tokens.json"), &serde_json::to_vec_pretty(t)?)
    }

    /// Objects (commits + files) needed to have every commit in `commits`
    pub fn objects_for(&self, commits: &[String]) -> Result<Vec<String>> {
        let mut seen = HashSet::new();
        let mut out = vec![];
        for c in commits {
            if seen.insert(c.clone()) {
                out.push(c.clone());
            }
            for e in self.read_commit(c)?.tree.values() {
                if seen.insert(e.hash.clone()) {
                    out.push(e.hash.clone());
                }
            }
        }
        Ok(out)
    }
}

pub fn has_markers(d: &[u8]) -> bool {
    String::from_utf8_lossy(d).lines().any(|l| l.starts_with("<<<<<<< ") || l.starts_with(">>>>>>> "))
}

fn remove_empty_parents(root: &Path, file: &Path) {
    let mut d = file.parent();
    while let Some(p) = d {
        if p == root || fs::remove_dir(p).is_err() {
            break;
        }
        d = p.parent();
    }
}

#[cfg(unix)]
fn is_exec(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}
#[cfg(not(unix))]
fn is_exec(_: &Path) -> bool {
    false
}

#[cfg(unix)]
fn set_exec(p: &Path, exec: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if exec { 0o755 } else { 0o644 };
    Ok(fs::set_permissions(p, fs::Permissions::from_mode(mode))?)
}
#[cfg(not(unix))]
fn set_exec(_: &Path, _: bool) -> Result<()> {
    Ok(())
}

pub fn write_private(p: &Path, data: &[u8]) -> Result<()> {
    fs::write(p, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_malicious_paths() {
        for p in ["../evil", "/etc/passwd", "a/../../x", ".pvc/tokens.json", ".git/hooks/x", "", "./a/../.."] {
            assert!(safe_path(p).is_err(), "must reject {p}");
        }
        assert!(safe_path("src/main.rs").is_ok());
        assert!(valid_branch("../x").is_err());
        assert!(valid_branch("a/b").is_err());
        assert!(valid_branch("main").is_ok());
    }
    #[test]
    fn rejects_object_with_wrong_hash() {
        let d = std::env::temp_dir().join(format!("pvct{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let r = Repo::init(&d).unwrap();
        assert!(r.put_verified(&hash(b"abc"), b"abc").is_ok());
        assert!(r.put_verified(&hash(b"abc"), b"evil").is_err());
        // a malicious commit with a ../ path is rejected when read
        let mut t = Tree::new();
        t.insert("../../pwned".into(), Entry { hash: hash(b"abc"), exec: false });
        let c = Commit { parent: None, merge: None, message: "x".into(), time: 0, tree: t };
        let h = r.write_obj(&serde_json::to_vec(&c).unwrap()).unwrap();
        assert!(r.read_commit(&h).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
}


#[cfg(test)]
mod security_tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pvcsec-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn blocks_case_and_unicode_variants_of_internal_dirs() {
        for p in [
            ".PVC/tokens.json", ".Pvc/node.key", ".pvc./refs/main", ".pvc /x", ".GIT/hooks/pre-commit",
            "sub/.git/config", ".p\u{200C}vc/tokens.json", ".pv\u{FEFF}c/x", "a\\..\\b", "C:/x", "a\u{1b}[31m",
            "a//b", "x/", "/x", "a/./b", "..", "",
        ] {
            assert!(safe_path(p).is_err(), "must reject {p:?}");
        }
        for p in ["src/main.rs", ".gitignore", ".pvcignore", "docs/.github/x.yml", "tiếng việt/ảnh.png" /* non-ASCII names are fine */] {
            assert!(safe_path(p).is_ok(), "must allow {p:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_write_or_delete_through_symlinked_dir() {
        let base = tmp("symlink");
        let (repo_dir, outside) = (base.join("repo"), base.join("outside"));
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("victim.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(&outside, repo_dir.join("link")).unwrap();
        let r = Repo::init(&repo_dir).unwrap();
        let h = r.write_obj(b"pwned").unwrap();

        let mut evil = Tree::new();
        evil.insert("link/pwned.txt".into(), Entry { hash: h.clone(), exec: false });
        assert!(r.checkout(&Tree::new(), &evil).is_err());
        assert!(!outside.join("pwned.txt").exists());

        // deleting through a symlink must be skipped as well
        let mut old = Tree::new();
        old.insert("link/victim.txt".into(), Entry { hash: h, exec: false });
        r.checkout(&old, &Tree::new()).unwrap();
        assert!(outside.join("victim.txt").exists());
        fs::remove_dir_all(&base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replaces_symlink_file_instead_of_writing_through_it() {
        let base = tmp("symfile");
        let (repo_dir, outside) = (base.join("repo"), base.join("outside.txt"));
        fs::create_dir_all(&repo_dir).unwrap();
        fs::write(&outside, "original").unwrap();
        std::os::unix::fs::symlink(&outside, repo_dir.join("a.txt")).unwrap();
        let r = Repo::init(&repo_dir).unwrap();
        let mut t = Tree::new();
        t.insert("a.txt".into(), Entry { hash: r.write_obj(b"new").unwrap(), exec: false });
        r.checkout(&Tree::new(), &t).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "original");
        assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "new");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rejects_commit_with_bad_parent_hash_or_path() {
        let base = tmp("commit");
        let r = Repo::init(&base).unwrap();
        let bad = r.write_obj(br#"{"parent":"../../etc","message":"x","time":0,"tree":{}}"#).unwrap();
        assert!(r.read_commit(&bad).is_err());
        let bad2 = r.write_obj(br#"{"parent":null,"message":"x","time":0,"tree":{".PVC/tokens.json":{"hash":"0000000000000000000000000000000000000000000000000000000000000000","exec":false}}}"#).unwrap();
        assert!(r.read_commit(&bad2).is_err());
        assert!(r.read_obj("../../../etc/passwd").is_err());
        assert!(!r.has("../tokens.json"));
        assert!(valid_branch("../../tokens.json").is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn clean_strips_terminal_escapes() {
        assert_eq!(clean("ok\u{1b}[2J\u{7}x\tz"), "ok?[2J?x\tz");
    }
}
