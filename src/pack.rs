//! Which objects to send, in which order, and as what (full or delta).
//!
//! Given a target commit and a set of commits the receiver already has, we walk each new
//! commit's tree against its first parent's tree. Unchanged subtrees share a hash and are
//! skipped entirely; for a changed file, the previous version at the same path becomes the
//! delta base. Commits are processed oldest-first, so every delta base is either already on
//! the receiver or sent earlier in the same stream.
use crate::store::{KIND_DIR, Repo, TreeEnt, compress_delta};
use anyhow::{Result, bail};
use std::io::{Read, Write};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Don't use files larger than this as delta bases (zstd window / memory)
const MAX_DELTA_BASE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Item {
    pub hash: String,
    pub base: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum WireObj {
    /// zstd frame of the whole object
    Full { hash: String, z: Vec<u8> },
    /// uncompressed object; the whole batch is compressed together (cross-file matches)
    Raw { hash: String, data: Vec<u8> },
    /// zstd frame compressed with `base` (an object the receiver has) as dictionary
    Delta { hash: String, base: String, z: Vec<u8> },
}

impl WireObj {
    pub fn size(&self) -> usize {
        match self {
            WireObj::Full { z, .. } | WireObj::Delta { z, .. } => z.len() + 64,
            WireObj::Raw { data, .. } => data.len() + 64,
        }
    }
}

/// Commits reachable from `want` but not from `haves`, parents before children
pub fn commits_to_send(repo: &Repo, want: &str, haves: &HashSet<String>) -> Result<Vec<String>> {
    let set: HashSet<String> = repo.reachable(want, haves)?.into_iter().collect();
    // iterative post-order DFS => topological order (parents first)
    let mut order = Vec::with_capacity(set.len());
    let mut done = HashSet::new();
    let mut stack = vec![(want.to_string(), false)];
    while let Some((c, expanded)) = stack.pop() {
        if !set.contains(&c) || done.contains(&c) {
            continue;
        }
        if expanded {
            done.insert(c.clone());
            order.push(c);
            continue;
        }
        stack.push((c.clone(), true));
        let cm = repo.read_commit(&c)?;
        for p in cm.merge.iter().chain(cm.parent.iter()) {
            if set.contains(p) && !done.contains(p) {
                stack.push((p.clone(), false));
            }
        }
    }
    Ok(order)
}

/// Ordered list of objects the receiver needs to get from `haves` to `want`
pub fn plan(repo: &Repo, want: &str, haves: &HashSet<String>) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    let mut sent = HashSet::new();
    for c in commits_to_send(repo, want, haves)? {
        let cm = repo.read_commit(&c)?;
        let old_root = match &cm.parent {
            Some(p) => Some(repo.read_commit(p)?.tree),
            None => None,
        };
        walk(repo, &cm.tree, old_root.as_deref(), &mut out, &mut sent, 0)?;
        if sent.insert(c.clone()) {
            out.push(Item { hash: c, base: None });
        }
    }
    Ok(out)
}

fn walk(repo: &Repo, new: &str, old: Option<&str>, out: &mut Vec<Item>, sent: &mut HashSet<String>, depth: usize) -> Result<()> {
    if Some(new) == old || sent.contains(new) {
        return Ok(());
    }
    if depth > 128 {
        bail!("tree too deep");
    }
    let new_ents = repo.read_tree_obj(new)?;
    let old_ents: HashMap<String, TreeEnt> = match old {
        Some(o) => repo.read_tree_obj(o)?.into_iter().map(|e| (e.name.clone(), e)).collect(),
        None => HashMap::new(),
    };
    for e in &new_ents {
        let prev = old_ents.get(&e.name);
        if e.kind == KIND_DIR {
            let prev_dir = prev.filter(|p| p.kind == KIND_DIR).map(|p| p.hash.as_str());
            walk(repo, &e.hash, prev_dir, out, sent, depth + 1)?;
        } else {
            if prev.map(|p| &p.hash) == Some(&e.hash) || sent.contains(&e.hash) {
                continue;
            }
            let base = prev.filter(|p| p.kind != KIND_DIR).map(|p| p.hash.clone());
            sent.insert(e.hash.clone());
            out.push(Item { hash: e.hash.clone(), base });
        }
    }
    sent.insert(new.to_string());
    out.push(Item { hash: new.to_string(), base: old.map(|o| o.to_string()) });
    Ok(())
}

/// Encode one planned object for the wire: a delta when it beats compressing the object on
/// its own, otherwise the raw bytes (compressed later together with the rest of the batch)
pub fn encode(repo: &Repo, it: &Item) -> Result<WireObj> {
    let data = repo.read_obj(&it.hash)?;
    if let Some(b) = &it.base
        && let Ok(base) = repo.read_obj(b)
        && base.len() <= MAX_DELTA_BASE
        && let Ok(z) = compress_delta(&data, &base)
        && z.len() < repo.read_raw(&it.hash)?.len()
    {
        return Ok(WireObj::Delta { hash: it.hash.clone(), base: b.clone(), z });
    }
    Ok(WireObj::Raw { hash: it.hash.clone(), data })
}

/// Compress a whole batch with zstd long-distance matching, so similar files in the same
/// batch compress against each other (like Git's cross-file deltas)
pub fn seal(objs: &[WireObj]) -> Result<Vec<u8>> {
    let raw = postcard::to_stdvec(objs)?;
    let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3)?;
    e.long_distance_matching(true)?;
    e.window_log(26)?;
    e.include_contentsize(true)?;
    e.set_pledged_src_size(Some(raw.len() as u64))?;
    e.write_all(&raw)?;
    Ok(e.finish()?)
}

/// Inverse of `seal`, with an output limit (decompression-bomb safe)
pub fn open(z: &[u8], limit: u64) -> Result<Vec<WireObj>> {
    let mut d = zstd::stream::read::Decoder::new(z)?;
    d.window_log_max(27)?;
    let mut raw = Vec::new();
    d.take(limit + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > limit {
        bail!("batch too large");
    }
    Ok(postcard::from_bytes(&raw)?)
}

/// Store a received object (verifies hash; delta base must already be present)
pub fn apply(repo: &Repo, o: &WireObj) -> Result<()> {
    match o {
        WireObj::Full { hash, z } => repo.put_full(hash, z),
        WireObj::Raw { hash, data } => {
            if data.len() as u64 > crate::store::MAX_OBJECT {
                bail!("object too large");
            }
            repo.put_verified(hash, data)
        }
        WireObj::Delta { hash, base, z } => repo.put_delta(hash, base, z),
    }
}
