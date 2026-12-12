//! Local storage: zstd-compressed content-addressed objects (BLAKE3 of the uncompressed bytes),
//! Merkle trees (one object per directory), commits, branches, the stat index, checkout.
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

pub const DIR: &str = ".pvc";
/// On-disk format version. Bump on incompatible storage changes.
pub const FORMAT: &str = "2";
/// Largest object (uncompressed) pvc will read or accept: guards against decompression bombs
pub const MAX_OBJECT: u64 = 200 * 1024 * 1024;
/// Limits when expanding a tree: guards against "tree bombs" (a small DAG that expands hugely)
const MAX_TREE_FILES: usize = 1_000_000;
const MAX_TREE_NODES: usize = 250_000;
const MAX_TREE_DEPTH: usize = 128;
const ZSTD_LEVEL: i32 = 3;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub hash: String,
    pub exec: bool,
}

/// Flattened in-memory view of a tree: "dir/file" -> entry
pub type Tree = BTreeMap<String, Entry>;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub parent: Option<String>,
    /// second parent (merge commits only)
    pub merge: Option<String>,
    pub message: String,
    pub time: u64,
    /// hash of the root tree object
    pub tree: String,
}

pub const KIND_FILE: u8 = 0;
pub const KIND_EXEC: u8 = 1;
pub const KIND_DIR: u8 = 2;

/// One entry of a tree object (a directory)
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TreeEnt {
    pub name: String,
    pub kind: u8,
    pub hash: String,
}

/// Stat cache entry: lets `status`/`commit` skip reading files that haven't changed
#[derive(Serialize, Deserialize, Clone, Debug)]
struct IdxEnt {
    size: u64,
    mtime_ns: i128,
    ino: u64,
    exec: bool,
    hash: String,
}

#[derive(Serialize, Deserialize, Default)]
struct Index {
    entries: HashMap<String, IdxEnt>,
}

/// Encode a tree object. Entries must be sorted by name and unique (canonical form).
pub fn encode_tree(ents: &[TreeEnt]) -> Vec<u8> {
    postcard::to_stdvec(ents).expect("encode tree")
}

pub fn encode_commit(c: &Commit) -> Vec<u8> {
    postcard::to_stdvec(c).expect("encode commit")
}

/// Validate a single path component (a name inside a tree object)
fn valid_name(name: &str) -> Result<()> {
    if name.contains('/') {
        bail!("invalid name in tree: {}", clean(name));
    }
    safe_path(name)?;
    Ok(())
}

/// zstd-compress
pub fn compress(data: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(data, ZSTD_LEVEL)?)
}

/// zstd-compress `data` using `base` as a raw-content dictionary (a delta against `base`)
pub fn compress_delta(data: &[u8], base: &[u8]) -> Result<Vec<u8>> {
    let mut c = zstd::bulk::Compressor::with_dictionary(ZSTD_LEVEL, base)?;
    Ok(c.compress(data)?)
}

/// Decompress with an output size limit (decompression-bomb safe), optionally with a dictionary
pub fn decompress(z: &[u8], dict: Option<&[u8]>) -> Result<Vec<u8>> {
    if dict.is_none() {
        // fast path: frames we write declare their size; reuse one decompression context
        if let Ok(Some(n)) = zstd::zstd_safe::get_frame_content_size(z)
            && n <= MAX_OBJECT
        {
            thread_local! {
                static DCTX: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { std::cell::RefCell::new(None) };
            }
            let r = DCTX.with(|c| -> Result<Vec<u8>> {
                let mut c = c.borrow_mut();
                if c.is_none() {
                    *c = Some(zstd::bulk::Decompressor::new()?);
                }
                // capacity = declared size: a frame that lies about its size fails instead of growing
                Ok(c.as_mut().unwrap().decompress(z, n as usize)?)
            });
            return r;
        }
    }
    let mut out = Vec::new();
    match dict {
        Some(d) => zstd::stream::read::Decoder::with_dictionary(std::io::BufReader::new(z), d)?
            .take(MAX_OBJECT + 1)
            .read_to_end(&mut out)?,
        None => zstd::stream::read::Decoder::new(z)?.take(MAX_OBJECT + 1).read_to_end(&mut out)?,
    };
    if out.len() as u64 > MAX_OBJECT {
        bail!("object too large (limit {} MB)", MAX_OBJECT / 1024 / 1024);
    }
    Ok(out)
}

/// One change between two trees
pub struct Change {
    pub path: String,
    pub old: Option<Entry>,
    pub new: Option<Entry>,
}

/// Cached flat view of the tree HEAD points at (avoids reading every tree object on `status`)
#[derive(Serialize, Deserialize, Default)]
struct HeadCache {
    root: String,
    tree: Tree,
}


#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MergeState {
    pub theirs: String,
    pub label: String,
    pub conflicts: Vec<String>,
    /// a revert in progress: finishing it makes a normal (single-parent) commit
    #[serde(default)]
    pub revert: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Token {
    pub token: String, // hex 32 bytes
    pub role: String,  // "rw" | "ro"
    /// label shown in server logs and `pvc pushlog` (e.g. the machine or person using it)
    #[serde(default)]
    pub name: String,
}

/// One entry of `.pvc/pushlog` (JSON lines), written by the server for every accepted push
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PushRecord {
    pub time: u64,
    pub key: String,
    pub node: String,
    pub branch: String,
    pub old: Option<String>,
    pub new: String,
    pub commits: usize,
}

pub fn valid_key_name(n: &str) -> Result<()> {
    if n.is_empty() || n.len() > 64 || !n.bytes().all(|c| c.is_ascii_alphanumeric() || b"._@-".contains(&c)) {
        bail!("invalid key name {:?}: use 1-64 letters, digits, '.', '_', '@' or '-'", clean(n));
    }
    Ok(())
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
                let f = fs::read_to_string(d.join(DIR).join("FORMAT")).unwrap_or_default();
                if f.trim() != FORMAT {
                    bail!("this repository was created by an older pvc (storage format changed). Re-create it with `pvc init` / `pvc connect`");
                }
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
        fs::write(r.dir().join("FORMAT"), FORMAT)?;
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
    /// Compressed bytes of an object, exactly as stored (sent as-is over the wire)
    pub fn read_raw(&self, h: &str) -> Result<Vec<u8>> {
        if !valid_hash(h) {
            bail!("invalid hash");
        }
        fs::read(self.obj_path(h)).with_context(|| format!("missing object {h}"))
    }
    pub fn read_obj(&self, h: &str) -> Result<Vec<u8>> {
        decompress(&self.read_raw(h)?, None).with_context(|| format!("corrupt object {h}"))
    }
    fn store_raw(&self, h: &str, z: &[u8]) -> Result<()> {
        let p = self.obj_path(h);
        if !p.exists() {
            fs::create_dir_all(p.parent().unwrap())?;
            let tmp = p.with_extension(format!("tmp{}", std::process::id()));
            fs::write(&tmp, z)?;
            fs::rename(tmp, &p)?;
        }
        Ok(())
    }
    pub fn write_obj(&self, data: &[u8]) -> Result<String> {
        let h = hash(data);
        if !self.obj_path(&h).exists() {
            self.store_raw(&h, &compress(data)?)?;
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
    /// Store a received zstd frame after decompressing (size-limited) and verifying its hash
    pub fn put_full(&self, h: &str, z: &[u8]) -> Result<()> {
        if !valid_hash(h) {
            bail!("invalid hash");
        }
        if self.has(h) {
            return Ok(());
        }
        let data = decompress(z, None)?;
        if hash(&data) != h {
            bail!("object {h} failed hash verification — rejected");
        }
        self.store_raw(h, z)
    }
    /// Store a received delta (zstd with `base` as dictionary) after verifying the result's hash
    pub fn put_delta(&self, h: &str, base: &str, z: &[u8]) -> Result<()> {
        if !valid_hash(h) || !valid_hash(base) {
            bail!("invalid hash");
        }
        if self.has(h) {
            return Ok(());
        }
        let b = self.read_obj(base).with_context(|| format!("delta base {base} is missing"))?;
        let data = decompress(z, Some(&b))?;
        self.put_verified(h, &data)
    }

    pub fn read_commit(&self, h: &str) -> Result<Commit> {
        let c: Commit = postcard::from_bytes(&self.read_obj(h)?).context("corrupt commit")?;
        for p in c.parent.iter().chain(c.merge.iter()) {
            if !valid_hash(p) {
                bail!("commit has an invalid parent hash");
            }
        }
        if !valid_hash(&c.tree) {
            bail!("commit has an invalid tree hash");
        }
        Ok(c)
    }

    /// Read one tree object and check it is canonical: valid names, sorted, unique, known kinds
    pub fn read_tree_obj(&self, h: &str) -> Result<Vec<TreeEnt>> {
        let ents: Vec<TreeEnt> = postcard::from_bytes(&self.read_obj(h)?).context("corrupt tree")?;
        for (i, e) in ents.iter().enumerate() {
            valid_name(&e.name)?;
            if e.kind > KIND_DIR || !valid_hash(&e.hash) {
                bail!("corrupt tree entry");
            }
            if i > 0 && ents[i - 1].name >= e.name {
                bail!("tree entries not sorted/unique");
            }
        }
        Ok(ents)
    }

    /// Expand a root tree into a flat map, with limits against tree bombs
    pub fn read_tree(&self, root: &str) -> Result<Tree> {
        let mut out = Tree::new();
        let mut nodes = 0usize;
        self.read_tree_into(root, "", 0, &mut out, &mut nodes)?;
        Ok(out)
    }
    fn read_tree_into(&self, h: &str, prefix: &str, depth: usize, out: &mut Tree, nodes: &mut usize) -> Result<()> {
        *nodes += 1;
        if depth > MAX_TREE_DEPTH || *nodes > MAX_TREE_NODES {
            bail!("tree too deep or too large");
        }
        let ents = self.read_tree_obj(h)?;
        if ents.is_empty() && depth > 0 {
            bail!("empty directory in tree (non-canonical)");
        }
        for e in ents {
            let path = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
            if e.kind == KIND_DIR {
                self.read_tree_into(&e.hash, &path, depth + 1, out, nodes)?;
            } else {
                safe_path(&path)?;
                out.insert(path, Entry { hash: e.hash, exec: e.kind == KIND_EXEC });
                if out.len() > MAX_TREE_FILES {
                    bail!("tree has too many files");
                }
            }
        }
        Ok(())
    }

    /// Write a flat tree as Merkle tree objects; returns the root hash
    pub fn write_tree(&self, tree: &Tree) -> Result<String> {
        #[derive(Default)]
        struct Node {
            files: BTreeMap<String, Entry>,
            dirs: BTreeMap<String, Node>,
        }
        let mut root = Node::default();
        for (p, e) in tree {
            let parts: Vec<&str> = p.split('/').collect();
            let mut n = &mut root;
            for d in &parts[..parts.len() - 1] {
                n = n.dirs.entry(d.to_string()).or_default();
            }
            n.files.insert(parts[parts.len() - 1].to_string(), e.clone());
        }
        fn write(repo: &Repo, n: &Node) -> Result<String> {
            let mut ents = Vec::with_capacity(n.files.len() + n.dirs.len());
            for (name, e) in &n.files {
                if n.dirs.contains_key(name) {
                    bail!("path is both a file and a directory: {}", clean(name));
                }
                ents.push(TreeEnt { name: name.clone(), kind: if e.exec { KIND_EXEC } else { KIND_FILE }, hash: e.hash.clone() });
            }
            for (name, d) in &n.dirs {
                ents.push(TreeEnt { name: name.clone(), kind: KIND_DIR, hash: write(repo, d)? });
            }
            ents.sort_by(|a, b| a.name.cmp(&b.name));
            repo.write_obj(&encode_tree(&ents))
        }
        write(self, &root)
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
        let Some(h) = commit else { return Ok(Tree::new()) };
        let root = self.read_commit(h)?.tree;
        if let Some(t) = self.load_head_cache(&root) {
            return Ok(t);
        }
        let t = self.read_tree(&root)?;
        // cache it when it's the tree HEAD points at
        if self.get_ref(&self.head_branch()?)?.as_deref() == Some(h.as_str()) {
            self.save_head_cache(&root, &t);
        }
        Ok(t)
    }
    fn load_head_cache(&self, root: &str) -> Option<Tree> {
        let d = fs::read(self.dir().join("headcache")).ok()?;
        let c: HeadCache = postcard::from_bytes(&d).ok()?;
        (c.root == root).then_some(c.tree)
    }
    pub fn save_head_cache(&self, root: &str, tree: &Tree) {
        let p = self.dir().join("headcache");
        let tmp = p.with_extension(format!("tmp{}", std::process::id()));
        let c = HeadCache { root: root.to_string(), tree: tree.clone() };
        if let Ok(d) = postcard::to_stdvec(&c)
            && fs::write(&tmp, d).is_ok()
        {
            let _ = fs::rename(tmp, p);
        }
    }

    /// Differences between two root trees, reading only subtrees whose hashes differ
    pub fn tree_diff(&self, old: Option<&str>, new: Option<&str>) -> Result<Vec<Change>> {
        let mut out = Vec::new();
        self.diff_into(old, new, "", 0, &mut out)?;
        Ok(out)
    }
    fn diff_into(&self, old: Option<&str>, new: Option<&str>, prefix: &str, depth: usize, out: &mut Vec<Change>) -> Result<()> {
        if old == new {
            return Ok(());
        }
        if depth > MAX_TREE_DEPTH || out.len() > MAX_TREE_FILES {
            bail!("tree too deep or too large");
        }
        let load = |h: Option<&str>| -> Result<BTreeMap<String, TreeEnt>> {
            Ok(match h {
                Some(h) => self.read_tree_obj(h)?.into_iter().map(|e| (e.name.clone(), e)).collect(),
                None => BTreeMap::new(),
            })
        };
        let (o, n) = (load(old)?, load(new)?);
        let names: std::collections::BTreeSet<&String> = o.keys().chain(n.keys()).collect();
        for name in names {
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let (oe, ne) = (o.get(name), n.get(name));
            if oe == ne {
                continue;
            }
            fn dir(e: Option<&TreeEnt>) -> Option<&str> {
                e.filter(|e| e.kind == KIND_DIR).map(|e| e.hash.as_str())
            }
            let file = |e: Option<&TreeEnt>| e.filter(|e| e.kind != KIND_DIR).map(|e| Entry { hash: e.hash.clone(), exec: e.kind == KIND_EXEC });
            if dir(oe).is_some() || dir(ne).is_some() {
                self.diff_into(dir(oe), dir(ne), &path, depth + 1, out)?;
            }
            let (of, nf) = (file(oe), file(ne));
            if of != nf {
                safe_path(&path)?;
                out.push(Change { path, old: of, new: nf });
            }
        }
        Ok(())
    }

    /// Move HEAD's working tree from commit `from` to commit `to` by applying only the
    /// differences, then refresh the HEAD cache
    pub fn checkout_commit(&self, from: &Option<String>, to: &str) -> Result<()> {
        let old_root = match from {
            Some(f) => Some(self.read_commit(f)?.tree),
            None => None,
        };
        let new_root = self.read_commit(to)?.tree;
        let changes = self.tree_diff(old_root.as_deref(), Some(&new_root))?;
        // validate everything first
        for c in &changes {
            if let Some(e) = &c.new {
                self.target(&c.path)?;
                if !self.has(&e.hash) {
                    bail!("missing data for file {}", clean(&c.path));
                }
            }
        }
        // Never lose local data: every path we are about to write or delete must currently
        // hold exactly the old committed version (or already the new one). Untracked or
        // ignored files that the change doesn't touch are left alone.
        let mut conflicts = Vec::new();
        let deleted: HashSet<&str> = changes.iter().filter(|c| c.new.is_none()).map(|c| c.path.as_str()).collect();
        for c in &changes {
            let fp = self.target(&c.path)?;
            let old_h = c.old.as_ref().map(|e| &e.hash);
            let new_h = c.new.as_ref().map(|e| &e.hash);
            let ok = match fs::symlink_metadata(&fp) {
                Ok(m) if m.is_file() => {
                    let cur = hash(&fs::read(&fp)?);
                    Some(&cur) == old_h || Some(&cur) == new_h
                }
                // a directory where a file goes: fine only if every file inside is being
                // deleted by this same change (a tracked directory turning into a file)
                Ok(m) if m.is_dir() => c.old.is_none() && dir_fully_deleted(&fp, &c.path, &deleted),
                Ok(_) => false,
                Err(_) => old_h.is_none() || new_h.is_none(),
            };
            // a file where a parent directory must go: fine only if that file is being deleted
            let parents_ok = c.new.is_none()
                || c.path.match_indices('/').all(|(i, _)| {
                    let parent = &c.path[..i];
                    match fs::symlink_metadata(self.root.join(parent)) {
                        Ok(m) if !m.is_dir() => deleted.contains(parent),
                        _ => true,
                    }
                });
            if !ok || !parents_ok {
                conflicts.push(clean(&c.path));
            }
        }
        if !conflicts.is_empty() {
            let more = if conflicts.len() > 5 { format!(" (+{} more)", conflicts.len() - 5) } else { String::new() };
            conflicts.truncate(5);
            bail!(
                "would overwrite or delete local changes in: {}{more} — commit, move or delete them first",
                conflicts.join(", ")
            );
        }
        let mut old_t = Tree::new();
        let mut new_t = Tree::new();
        for c in &changes {
            if let Some(e) = &c.old {
                old_t.insert(c.path.clone(), e.clone());
            }
            if let Some(e) = &c.new {
                new_t.insert(c.path.clone(), e.clone());
            }
        }
        self.checkout(&old_t, &new_t)?;
        // patch the cached flat tree instead of re-reading every tree object
        if let Some(r) = &old_root
            && let Some(mut t) = self.load_head_cache(r)
        {
            for c in changes {
                match c.new {
                    Some(e) => t.insert(c.path, e),
                    None => t.remove(&c.path),
                };
            }
            self.save_head_cache(&new_root, &t);
        }
        Ok(())
    }

    // ---------- history ----------
    // ---------- tags ----------
    fn tag_path(&self, name: &str) -> Result<PathBuf> {
        valid_branch(name)?;
        Ok(self.dir().join("tags").join(name))
    }
    pub fn get_tag(&self, name: &str) -> Result<Option<String>> {
        match fs::read_to_string(self.tag_path(name)?) {
            Ok(s) if valid_hash(s.trim()) => Ok(Some(s.trim().to_string())),
            _ => Ok(None),
        }
    }
    pub fn set_tag(&self, name: &str, h: &str) -> Result<()> {
        if !valid_hash(h) {
            bail!("invalid hash");
        }
        let p = self.tag_path(name)?;
        fs::create_dir_all(p.parent().unwrap())?;
        Ok(fs::write(p, h)?)
    }
    pub fn delete_tag(&self, name: &str) -> Result<bool> {
        Ok(fs::remove_file(self.tag_path(name)?).is_ok())
    }
    /// All tags, sorted by name
    pub fn tags(&self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.dir().join("tags")) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if let Ok(Some(h)) = self.get_tag(&n) {
                    out.push((n, h));
                }
            }
        }
        out.sort();
        Ok(out)
    }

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

    /// Resolve a revision: HEAD, a branch or tag name, or a hash prefix (4+ chars), with optional ~N (N commits back)
    pub fn resolve(&self, spec: &str) -> Result<String> {
        let (base, back) = match spec.split_once('~') {
            Some((b, n)) => (b, if n.is_empty() { 1 } else { n.parse::<usize>().map_err(|_| anyhow!("invalid revision syntax: {spec}"))? }),
            None => (spec, 0),
        };
        let mut h = if base == "HEAD" || base.is_empty() {
            self.get_ref(&self.head_branch()?)?.ok_or_else(|| anyhow!("no commits yet"))?
        } else if let Some(h) = valid_branch(base).ok().and_then(|_| self.get_ref(base).ok().flatten()) {
            h
        } else if let Some(h) = valid_branch(base).ok().and_then(|_| self.get_tag(base).ok().flatten()) {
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
    fn load_index(&self) -> Index {
        fs::read(self.dir().join("index")).ok().and_then(|d| postcard::from_bytes(&d).ok()).unwrap_or_default()
    }
    fn save_index(&self, idx: &Index) {
        let p = self.dir().join("index");
        let tmp = p.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(d) = postcard::to_stdvec(idx)
            && fs::write(&tmp, d).is_ok()
        {
            let _ = fs::rename(tmp, p);
        }
    }

    /// Scan the working directory. Files whose size/mtime/inode match the index are not re-read.
    /// With `store`, new file contents are written to the object store.
    pub fn scan(&self, store: bool) -> Result<Tree> {
        let mut old = self.load_index();
        let old_len = old.entries.len();
        let mut idx = Index { entries: HashMap::with_capacity(old_len) };
        let mut changed = false;
        let now_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos() as i128;
        let mut tree = Tree::new();
        for (rel_s, full, meta) in walk_tree(&self.root)? {
            let (size, mtime_ns, ino, exec) = stat_key(&meta);
            // take the entry out of the old index (no clone); unchanged files reuse their hash
            let cached = old.entries.remove(&rel_s).filter(|e| {
                e.size == size && e.mtime_ns == mtime_ns && e.ino == ino && e.exec == exec && (!store || self.has(&e.hash))
            });
            let h = match cached {
                Some(e) => e.hash,
                None => {
                    changed = true;
                    let data = fs::read(&full)?;
                    if store { self.write_obj(&data)? } else { hash(&data) }
                }
            };
            // "racy" files modified within the last 2 s are not cached: a later edit in the
            // same timestamp tick would otherwise go unnoticed
            if mtime_ns < now_ns - 2_000_000_000 {
                idx.entries.insert(rel_s.clone(), IdxEnt { size, mtime_ns, ino, exec, hash: h.clone() });
            } else {
                changed = true;
            }
            tree.insert(rel_s, Entry { hash: h, exec });
        }
        if changed || idx.entries.len() != old_len {
            self.save_index(&idx);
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
            tree: self.write_tree(&tree)?,
        };
        self.write_obj(&encode_commit(&c))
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
        let second = merging.and_then(|m| (!m.revert).then_some(m.theirs));
        let h = self.write_commit(parent, second, message, tree.clone())?;
        self.set_ref(&branch, &h)?;
        self.save_head_cache(&self.read_commit(&h)?.tree, &tree);
        self.clear_merge_state();
        Ok(Some(h))
    }

    /// Convert a path typed by the user (relative to the current directory) into a repo path
    pub fn repo_path(&self, arg: &str) -> Result<String> {
        let abs = std::env::current_dir()?.join(arg);
        let mut parts: Vec<String> = Vec::new();
        for c in abs.components() {
            match c {
                Component::ParentDir => {
                    parts.pop();
                }
                Component::Normal(x) => parts.push(x.to_string_lossy().to_string()),
                _ => {}
            }
        }
        let root: Vec<String> = self
            .root
            .components()
            .filter_map(|c| match c {
                Component::Normal(x) => Some(x.to_string_lossy().to_string()),
                _ => None,
            })
            .collect();
        if parts.len() < root.len() || parts[..root.len()] != root[..] {
            bail!("{} is outside the repository", clean(arg));
        }
        Ok(parts[root.len()..].join("/"))
    }

    /// Commit only the given files/directories; other changes stay uncommitted
    pub fn commit_paths(&self, message: &str, args: &[String]) -> Result<Option<String>> {
        if self.merge_state()?.is_some() {
            bail!("a merge is in progress — finish it with a full `pvc commit -m ...`");
        }
        let branch = self.head_branch()?;
        let parent = self.get_ref(&branch)?;
        let head = self.tree_of(&parent)?;
        let work = self.scan(false)?;
        let mut tree = head.clone();
        for arg in args {
            let p = self.repo_path(arg)?;
            let hit = |k: &String| p.is_empty() || k == &p || k.starts_with(&format!("{p}/"));
            let in_work: Vec<&String> = work.keys().filter(|k| hit(k)).collect();
            let in_head: Vec<String> = head.keys().filter(|k| hit(k)).cloned().collect();
            if in_work.is_empty() && in_head.is_empty() {
                bail!("no such file or directory in the repository: {}", clean(arg));
            }
            // deletions: tracked files under the path that are gone from disk
            for k in in_head {
                if !work.contains_key(&k) {
                    tree.remove(&k);
                }
            }
            for k in in_work {
                let e = &work[k];
                if head.get(k) != Some(e) {
                    let data = fs::read(self.root.join(safe_path(k)?))?;
                    self.write_obj(&data)?;
                    tree.insert(k.clone(), e.clone());
                }
            }
        }
        if tree == head {
            return Ok(None);
        }
        let h = self.write_commit(parent, None, message, tree.clone())?;
        self.set_ref(&branch, &h)?;
        self.save_head_cache(&self.read_commit(&h)?.tree, &tree);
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
    /// Stable identity used when this clone connects to others (separate from node.key, which
    /// is the identity this repo serves under)
    pub fn client_key(&self) -> Result<iroh::SecretKey> {
        let p = self.dir().join("client.key");
        if let Ok(b) = fs::read(&p)
            && let Ok(arr) = <[u8; 32]>::try_from(b.as_slice())
        {
            return Ok(iroh::SecretKey::from_bytes(&arr));
        }
        let sk = iroh::SecretKey::generate();
        write_private(&p, &sk.to_bytes())?;
        Ok(sk)
    }
    pub fn tokens(&self) -> Result<Vec<Token>> {
        Ok(serde_json::from_slice(&fs::read(self.dir().join("tokens.json"))?)?)
    }
    pub fn save_tokens(&self, t: &[Token]) -> Result<()> {
        write_private(&self.dir().join("tokens.json"), &serde_json::to_vec_pretty(t)?)
    }

    pub fn append_pushlog(&self, r: &PushRecord) -> Result<()> {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(self.dir().join("pushlog"))?;
        writeln!(f, "{}", serde_json::to_string(r)?)?;
        Ok(())
    }
    pub fn pushlog(&self) -> Result<Vec<PushRecord>> {
        let d = fs::read_to_string(self.dir().join("pushlog")).unwrap_or_default();
        Ok(d.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    /// Check that every commit in `commits` is fully present: parents, all trees (canonical,
    /// valid names) and all file data. Each object is checked once, so this is O(unique objects).
    pub fn verify_complete(&self, commits: &[String]) -> Result<()> {
        let mut counts = HashMap::new();
        let mut blobs = HashSet::new();
        for c in commits {
            let cm = self.read_commit(c)?;
            for p in cm.parent.iter().chain(cm.merge.iter()) {
                if !self.has(p) {
                    bail!("missing parent commit");
                }
            }
            // Subtrees identical (same hash, same path) to the first parent's are skipped:
            // the parent is either already trusted or verified in this same call.
            let base = match &cm.parent {
                Some(p) => Some(self.read_commit(p)?.tree),
                None => None,
            };
            self.verify_tree(&cm.tree, base.as_deref(), 0, &mut counts, &mut blobs)?;
        }
        Ok(())
    }
    /// Counts the files a tree adds relative to `base` (memoized), so a "tree bomb" — a small
    /// DAG that expands to billions of paths — is rejected in O(objects)
    fn verify_tree(&self, h: &str, base: Option<&str>, depth: usize, counts: &mut HashMap<(String, Option<String>), u64>, blobs: &mut HashSet<String>) -> Result<u64> {
        if Some(h) == base {
            return Ok(0);
        }
        let key = (h.to_string(), base.map(|b| b.to_string()));
        if let Some(n) = counts.get(&key) {
            return Ok(*n);
        }
        if depth > MAX_TREE_DEPTH {
            bail!("tree too deep");
        }
        let ents = self.read_tree_obj(h)?;
        if ents.is_empty() && depth > 0 {
            bail!("empty directory in tree (non-canonical)");
        }
        let base_ents: HashMap<String, TreeEnt> = match base {
            Some(b) => self.read_tree_obj(b)?.into_iter().map(|e| (e.name.clone(), e)).collect(),
            None => HashMap::new(),
        };
        let mut n: u64 = 0;
        for e in ents {
            let prev = base_ents.get(&e.name);
            if e.kind == KIND_DIR {
                let pb = prev.filter(|p| p.kind == KIND_DIR).map(|p| p.hash.as_str());
                n = n.saturating_add(self.verify_tree(&e.hash, pb, depth + 1, counts, blobs)?);
            } else if prev.map(|p| &p.hash) != Some(&e.hash) {
                n += 1;
                if blobs.insert(e.hash.clone()) && !self.has(&e.hash) {
                    bail!("missing file data");
                }
            }
            if n > MAX_TREE_FILES as u64 {
                bail!("tree expands to too many files (limit {MAX_TREE_FILES})");
            }
        }
        counts.insert(key, n);
        Ok(n)
    }
}

type Found = (String, PathBuf, fs::Metadata);
type Matchers = Vec<std::sync::Arc<ignore::gitignore::Gitignore>>;
/// A directory still to walk: (absolute path, repo-relative path, ignore rules in effect)
type DirJob = (PathBuf, String, Matchers);

/// List one directory honoring .gitignore/.pvcignore. Ignore files are only loaded in
/// directories that actually contain them (known from the listing, no extra stat calls).
/// Returns files, and subdirectories with the matcher chain that applies to them.
fn list_dir(dir: &Path, rel: &str, matchers: &Matchers) -> Result<(Vec<Found>, Vec<DirJob>)> {
    let ents: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    let has = |n: &str| ents.iter().any(|e| e.file_name() == n);
    let (gi, pi) = (has(".gitignore"), has(".pvcignore"));
    let mut chain = matchers.clone();
    if gi || pi {
        let mut b = ignore::gitignore::GitignoreBuilder::new(dir);
        if gi {
            b.add(dir.join(".gitignore"));
        }
        if pi {
            b.add(dir.join(".pvcignore"));
        }
        chain.push(std::sync::Arc::new(b.build()?));
    }
    let (mut files, mut dirs) = (Vec::new(), Vec::new());
    for e in ents {
        let name = e.file_name();
        if name == ".git" || (rel.is_empty() && name == DIR) {
            continue;
        }
        let ft = e.file_type()?;
        if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
            continue; // skip symlinks and special files
        }
        let path = e.path();
        // deepest ignore file wins; a whitelist (!pattern) overrides parents
        let mut ignored = false;
        for m in chain.iter().rev() {
            let r = m.matched(&path, ft.is_dir());
            if r.is_ignore() {
                ignored = true;
                break;
            }
            if r.is_whitelist() {
                break;
            }
        }
        if ignored {
            continue;
        }
        let name_s = name.to_string_lossy();
        let child = if rel.is_empty() { name_s.to_string() } else { format!("{rel}/{name_s}") };
        if ft.is_dir() {
            dirs.push((path, child, chain.clone()));
        } else {
            files.push((child, path, e.metadata()?));
        }
    }
    Ok((files, dirs))
}

/// Walk the working tree, in parallel when there are enough directories
fn walk_tree(root: &Path) -> Result<Vec<Found>> {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(8);
    let mut out = Vec::new();
    // breadth-first until there's enough work to share
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), String::new(), Matchers::new())]);
    while let Some((d, rel, m)) = queue.pop_front() {
        let (f, sub) = list_dir(&d, &rel, &m)?;
        out.extend(f);
        queue.extend(sub);
        if threads > 1 && queue.len() >= threads * 8 {
            break;
        }
    }
    if queue.is_empty() {
        return Ok(out);
    }
    let jobs = std::sync::Mutex::new(Vec::from(queue));
    let results: Vec<Result<Vec<Found>>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads.max(1))
            .map(|_| {
                sc.spawn(|| -> Result<Vec<Found>> {
                    let mut local = Vec::new();
                    loop {
                        let job = jobs.lock().unwrap().pop();
                        let Some((d, rel, m)) = job else { break };
                        // depth-first within a job; share new subdirectories when others are idle
                        let mut stack = vec![(d, rel, m)];
                        while let Some((d, rel, m)) = stack.pop() {
                            let (f, sub) = list_dir(&d, &rel, &m)?;
                            local.extend(f);
                            let mut q = jobs.lock().unwrap();
                            for s in sub {
                                if q.len() < threads {
                                    q.push(s);
                                } else {
                                    stack.push(s);
                                }
                            }
                        }
                    }
                    Ok(local)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for r in results {
        out.extend(r?);
    }
    Ok(out)
}

/// True if every regular file under `dir` (repo path `rel`) is in `deleted`
fn dir_fully_deleted(dir: &Path, rel: &str, deleted: &HashSet<&str>) -> bool {
    let Ok(rd) = fs::read_dir(dir) else { return false };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let child = format!("{rel}/{name}");
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                if !dir_fully_deleted(&e.path(), &child, deleted) {
                    return false;
                }
            }
            Ok(t) if t.is_file() => {
                if !deleted.contains(child.as_str()) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// (size, mtime in ns, inode, exec bit) used by the stat index
fn stat_key(m: &fs::Metadata) -> (u64, i128, u64, bool) {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        (m.len(), mtime, m.ino(), m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        (m.len(), mtime, 0, false)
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
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let r = Repo::init(&d).unwrap();
        assert!(r.put_verified(&hash(b"abc"), b"abc").is_ok());
        assert!(r.put_verified(&hash(b"abc"), b"evil").is_err());
        assert!(r.put_full(&hash(b"zz"), &compress(b"evil").unwrap()).is_err());
        assert!(r.put_full(&hash(b"zz"), b"not zstd").is_err());
        // delta roundtrip + tampered delta
        let z = compress_delta(b"hello world v2", b"hello world").unwrap();
        r.write_obj(b"hello world").unwrap();
        assert!(r.put_delta(&hash(b"hello world v2"), &hash(b"hello world"), &z).is_ok());
        assert_eq!(r.read_obj(&hash(b"hello world v2")).unwrap(), b"hello world v2");
        assert!(r.put_delta(&hash(b"other"), &hash(b"hello world"), &z).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tree_roundtrip_and_index() {
        let d = std::env::temp_dir().join(format!("pvctree{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/deep/er")).unwrap();
        std::fs::write(d.join("a.txt"), "a").unwrap();
        std::fs::write(d.join("src/main.rs"), "fn main(){}").unwrap();
        std::fs::write(d.join("src/deep/er/x.rs"), "x").unwrap();
        let r = Repo::init(&d).unwrap();
        let t = r.scan(true).unwrap();
        let root = r.write_tree(&t).unwrap();
        assert_eq!(r.read_tree(&root).unwrap(), t);
        assert_eq!(r.write_tree(&t).unwrap(), root, "deterministic");
        // index: same size + mtime would hide an edit only if the file is cached; edits change mtime
        r.commit("c1").unwrap();
        std::fs::write(d.join("a.txt"), "b").unwrap(); // same size, new content
        let (_, m, _) = r.status().unwrap();
        assert_eq!(m, vec!["a.txt".to_string()]);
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
        let mk = |parent: Option<&str>, tree: &str| {
            encode_commit(&Commit { parent: parent.map(|s| s.to_string()), merge: None, message: "x".into(), time: 0, tree: tree.into() })
        };
        let good_tree = r.write_tree(&Tree::new()).unwrap();
        let bad = r.write_obj(&mk(Some("../../etc"), &good_tree)).unwrap();
        assert!(r.read_commit(&bad).is_err());
        let bad2 = r.write_obj(&mk(None, "../tree")).unwrap();
        assert!(r.read_commit(&bad2).is_err());
        let evil_tree = r
            .write_obj(&encode_tree(&[TreeEnt { name: ".PVC".into(), kind: KIND_FILE, hash: hash(b"x") }]))
            .unwrap();
        assert!(r.read_tree(&evil_tree).is_err());
        assert!(r.read_obj("../../../etc/passwd").is_err());
        assert!(!r.has("../tokens.json"));
        assert!(valid_branch("../../tokens.json").is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn walker_honors_gitignore_semantics() {
        let d = tmp("walker");
        for f in ["target/a.o", "x.log", "keep.log", "sub/secret.txt", "sub/ok.txt", "sub/deep/secret.txt", "sub/.git/config", "src/main.rs", "node_modules/m/i.js"] {
            let p = d.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x").unwrap();
        }
        fs::write(d.join(".gitignore"), "target/\n*.log\n!keep.log\n").unwrap();
        fs::write(d.join(".pvcignore"), "node_modules/\n").unwrap();
        fs::write(d.join("sub/.gitignore"), "secret.txt\n").unwrap();
        let r = Repo::init(&d).unwrap();
        let got: Vec<String> = r.scan(false).unwrap().into_keys().collect();
        assert_eq!(got, vec![".gitignore", ".pvcignore", "keep.log", "src/main.rs", "sub/.gitignore", "sub/ok.txt"]);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn checkout_commit_applies_diff_and_keeps_cache_consistent() {
        let a = tmp("co-src");
        let w = |p: &str, c: &str| {
            let f = a.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, c).unwrap();
        };
        w("a.txt", "1");
        w("d/x.txt", "x");
        w("d/y.txt", "y");
        w("p", "file");
        let r = Repo::init(&a).unwrap();
        let c1 = r.commit("c1").unwrap().unwrap();
        w("a.txt", "2");
        fs::remove_file(a.join("d/y.txt")).unwrap();
        w("d/z.txt", "z");
        fs::remove_file(a.join("p")).unwrap();
        w("p/q.txt", "now a dir");
        let c2 = r.commit("c2").unwrap().unwrap();
        // go back to c1 and forward to c2 using diff-based checkout
        r.checkout_commit(&Some(c2.clone()), &c1).unwrap();
        r.set_ref("main", &c1).unwrap();
        assert_eq!(fs::read_to_string(a.join("p")).unwrap(), "file");
        assert!(!a.join("d/z.txt").exists());
        assert!(r.is_clean().unwrap(), "clean after checkout to c1");
        r.checkout_commit(&Some(c1.clone()), &c2).unwrap();
        r.set_ref("main", &c2).unwrap();
        assert_eq!(fs::read_to_string(a.join("p/q.txt")).unwrap(), "now a dir");
        assert_eq!(fs::read_to_string(a.join("a.txt")).unwrap(), "2");
        assert!(!a.join("d/y.txt").exists());
        assert!(r.is_clean().unwrap(), "clean after checkout to c2");
        assert_eq!(r.tree_of(&Some(c2.clone())).unwrap(), r.read_tree(&r.read_commit(&c2).unwrap().tree).unwrap());
        fs::remove_dir_all(&a).unwrap();
    }

    #[test]
    fn checkout_never_loses_local_data() {
        let d = tmp("guard");
        let w = |p: &str, c: &str| fs::write(d.join(p), c).unwrap();
        w("a.txt", "a1");
        let r = Repo::init(&d).unwrap();
        let c1 = r.commit("c1").unwrap().unwrap();
        w("a.txt", "a2");
        w("b.txt", "b-from-remote");
        let c2 = r.commit("c2").unwrap().unwrap();
        let back = |r: &Repo| {
            let _ = fs::remove_file(d.join("b.txt"));
            w("a.txt", "a1");
            r.set_ref("main", &c1).unwrap();
        };
        // 1. untracked file the change doesn't touch: allowed, file kept
        back(&r);
        w("server-only.txt", "keep me");
        r.checkout_commit(&Some(c1.clone()), &c2).unwrap();
        assert_eq!(fs::read_to_string(d.join("server-only.txt")).unwrap(), "keep me");
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "b-from-remote");
        // 2. untracked file at an incoming path with different content: refused, kept
        back(&r);
        w("b.txt", "local b");
        assert!(r.checkout_commit(&Some(c1.clone()), &c2).is_err());
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "local b");
        // 3. same, but the file is ignored locally: still refused
        w(".pvcignore", "b.txt\n");
        assert!(r.checkout_commit(&Some(c1.clone()), &c2).is_err());
        assert_eq!(fs::read_to_string(d.join("b.txt")).unwrap(), "local b");
        fs::remove_file(d.join(".pvcignore")).unwrap();
        // 4. tracked file modified locally and touched by the change: refused, kept
        back(&r);
        w("a.txt", "edited on server");
        assert!(r.checkout_commit(&Some(c1.clone()), &c2).is_err());
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "edited on server");
        // 5. incoming file already present with identical content: allowed
        back(&r);
        w("b.txt", "b-from-remote");
        r.checkout_commit(&Some(c1.clone()), &c2).unwrap();
        r.set_ref("main", &c2).unwrap();
        // 6. an untracked file sits where an incoming directory must be created: refused
        fs::create_dir_all(d.join("sub")).unwrap();
        w("sub/x.txt", "x");
        let c3 = r.commit("c3").unwrap().unwrap();
        fs::remove_dir_all(d.join("sub")).unwrap();
        r.set_ref("main", &c2).unwrap();
        w("sub", "an untracked file named like the directory");
        assert!(r.checkout_commit(&Some(c2.clone()), &c3).is_err());
        assert_eq!(fs::read_to_string(d.join("sub")).unwrap(), "an untracked file named like the directory");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn commit_only_selected_paths() {
        let d = tmp("partial");
        let w = |p: &str, c: &str| {
            let f = d.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, c).unwrap();
        };
        w("a.txt", "a1");
        w("b.txt", "b1");
        w("src/x.rs", "x1");
        w("src/y.rs", "y1");
        let r = Repo::init(&d).unwrap();
        r.commit("c1").unwrap();
        w("a.txt", "a2");
        w("b.txt", "b2");
        w("src/x.rs", "x2");
        fs::remove_file(d.join("src/y.rs")).unwrap();
        w("src/new.rs", "n");
        // only a.txt
        r.commit_paths("only a", &[d.join("a.txt").to_string_lossy().to_string()]).unwrap().unwrap();
        let (_, m, _) = r.status().unwrap();
        assert_eq!(m, vec!["b.txt".to_string(), "src/x.rs".to_string()]);
        // a whole directory: modification, deletion and new file inside it
        r.commit_paths("src", &[d.join("src").to_string_lossy().to_string()]).unwrap().unwrap();
        let (a, m, del) = r.status().unwrap();
        assert!(a.is_empty() && del.is_empty());
        assert_eq!(m, vec!["b.txt".to_string()]);
        let head = r.tree_of(&r.get_ref("main").unwrap()).unwrap();
        assert!(head.contains_key("src/new.rs") && !head.contains_key("src/y.rs"));
        // errors: unknown path, path outside the repo; nothing to commit
        assert!(r.commit_paths("x", &[d.join("nope.txt").to_string_lossy().to_string()]).is_err());
        assert!(r.commit_paths("x", &["/etc/passwd".to_string()]).is_err());
        assert!(r.commit_paths("x", &[d.join("a.txt").to_string_lossy().to_string()]).unwrap().is_none());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn tags_resolve_and_validate() {
        let d = tmp("tags");
        fs::write(d.join("a"), "1").unwrap();
        let r = Repo::init(&d).unwrap();
        let c1 = r.commit("c1").unwrap().unwrap();
        fs::write(d.join("a"), "2").unwrap();
        r.commit("c2").unwrap().unwrap();
        r.set_tag("v1.0", &c1).unwrap();
        assert_eq!(r.resolve("v1.0").unwrap(), c1);
        assert_eq!(r.tags().unwrap(), vec![("v1.0".to_string(), c1.clone())]);
        assert!(r.set_tag("../evil", &c1).is_err());
        assert!(r.set_tag("v2", "not-a-hash").is_err());
        assert!(r.delete_tag("v1.0").unwrap());
        assert!(r.resolve("v1.0").is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn clean_strips_terminal_escapes() {
        assert_eq!(clean("ok\u{1b}[2J\u{7}x\tz"), "ok?[2J?x\tz");
    }
}
