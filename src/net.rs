//! Network protocol: QUIC over iroh (end-to-end encrypted, NAT traversal, relay fallback).
//! One request per stream: the client sends a 64-byte token + Req, the server replies with Resp.
use crate::pack;
use crate::store::{Repo, Token, valid_branch, valid_hash};
use std::collections::HashSet;
use anyhow::{Context, Result, anyhow, bail};
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::presets};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const ALPN: &[u8] = b"pvc/4";
const MAX_MSG: usize = 256 * 1024 * 1024;
const BATCH_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
enum Req {
    GetRef { branch: String },
    /// Objects needed to go from `haves` (commits the client has) to `want`, as a stream of
    /// full/delta objects in dependency order. `skip` resumes after a batch.
    Fetch { want: String, haves: Vec<String>, skip: u64 },
    /// Which of these objects the server doesn't have
    Missing { hashes: Vec<String> },
    /// Objects in dependency order (delta bases first), sealed with `pack::seal`
    Upload { z: Vec<u8> },
    Push { branch: String, old: Option<String>, new: String },
    // --- added in 0.6 (new variants go at the end so older peers keep working) ---
    ListTags,
    /// Create a tag on the server; tags are immutable there
    PushTag { name: String, commit: String },
    // --- added in 0.7 ---
    /// Follow the post-push hook run for a push of `commit` to `branch`, from byte `offset`
    HookStatus { branch: String, commit: String, offset: u64 },
    /// Last lines of the server's hook log
    HookLog { lines: u32 },
}

#[derive(Serialize, Deserialize)]
enum Resp {
    Err(String),
    Ref(Option<String>),
    Hashes(Vec<String>),
    /// `z` = sealed batch of objects; `count` = how many plan items it covers
    Pack { z: Vec<u8>, count: u64, done: bool },
    Ok,
    // --- added in 0.6 ---
    Tags(Vec<(String, String)>),
    // --- added in 0.7 ---
    Hook(HookView),
    Text(String),
}

/// Wire form of `hook::View`
#[derive(Serialize, Deserialize, Debug)]
pub struct HookView {
    pub state: String,
    pub data: Vec<u8>,
    pub offset: u64,
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub took_ms: u64,
    pub note: String,
}

fn check_hashes(v: &[String]) -> Result<()> {
    if v.len() > 5_000_000 || !v.iter().all(|h| valid_hash(h)) {
        bail!("invalid hash list");
    }
    Ok(())
}

// ---------- KEY = endpoint id (32B) + token (32B), base32 ----------
pub struct Key {
    pub id: EndpointId,
    pub token: String,
}

pub fn encode_key(id: &EndpointId, token_hex: &str) -> Result<String> {
    let mut b = id.as_bytes().to_vec();
    b.extend(data_encoding::HEXLOWER.decode(token_hex.as_bytes())?);
    Ok(data_encoding::BASE32_NOPAD.encode(&b).to_lowercase())
}

pub fn decode_key(s: &str) -> Result<Key> {
    let b = data_encoding::BASE32_NOPAD
        .decode(s.trim().to_uppercase().as_bytes())
        .map_err(|_| anyhow!("invalid key"))?;
    if b.len() != 64 {
        bail!("invalid key");
    }
    let id = EndpointId::from_bytes(b[..32].try_into()?).map_err(|_| anyhow!("invalid key"))?;
    Ok(Key { id, token: data_encoding::HEXLOWER.encode(&b[32..]) })
}

pub fn new_token() -> String {
    let mut b = [0u8; 32];
    getrandom(&mut b);
    data_encoding::HEXLOWER.encode(&b)
}

fn getrandom(buf: &mut [u8]) {
    use rand::Rng;
    rand::rng().fill_bytes(buf);
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------- SERVER ----------
pub async fn serve(repo: Repo, port: Option<u16>) -> Result<()> {
    let mut b = Endpoint::builder(presets::N0).secret_key(repo.secret_key()?).alpns(vec![ALPN.to_vec()]);
    if let Some(p) = port {
        b = b.bind_addr(SocketAddr::from(([0, 0, 0, 0], p)))?;
    }
    let ep = b.bind().await?;
    if tokio::time::timeout(std::time::Duration::from_secs(10), ep.online()).await.is_err() {
        eprintln!("warning: relay/discovery unreachable — clients can only connect directly with --addr");
    }
    println!("pvc serve — node {}", ep.id().fmt_short());
    for a in ep.addr().ip_addrs() {
        println!("  direct address: {a}");
    }
    println!("Waiting for connections... (Ctrl+C to stop)");
    accept_loop(ep, repo).await
}

async fn accept_loop(ep: Endpoint, repo: Repo) -> Result<()> {
    let repo = Arc::new(repo);
    let push_lock = Arc::new(Mutex::new(()));
    let fails = Arc::new(Mutex::new(std::collections::HashMap::<EndpointId, (u32, std::time::Instant)>::new()));

    while let Some(incoming) = ep.accept().await {
        let (repo, push_lock, fails) = (repo.clone(), push_lock.clone(), fails.clone());
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            let peer = conn.remote_id();
            loop {
                let Ok((mut send, mut recv)) = conn.accept_bi().await else { break };
                // slow down key guessing: block a node for 10 minutes after 5 failures
                {
                    let f = fails.lock().await;
                    if let Some((n, t)) = f.get(&peer)
                        && *n >= 5 && t.elapsed().as_secs() < 600 {
                            conn.close(1u32.into(), b"blocked");
                            break;
                        }
                }
                // Step 1: read exactly the 64-byte token and authenticate BEFORE accepting any payload
                let mut tok = [0u8; 64];
                if recv.read_exact(&mut tok).await.is_err() {
                    break;
                }
                let who = std::str::from_utf8(&tok).ok().and_then(|t| auth(&repo, t));
                let resp = match who {
                    None => {
                        let mut f = fails.lock().await;
                        let e = f.entry(peer).or_insert((0, std::time::Instant::now()));
                        e.0 += 1;
                        e.1 = std::time::Instant::now();
                        eprintln!("rejected invalid key from {}", peer.fmt_short());
                        drop(f);
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        Resp::Err("invalid key".into())
                    }
                    // Step 2: authenticated, now read the request
                    Some(key) => {
                        fails.lock().await.remove(&peer);
                        match recv.read_to_end(MAX_MSG).await {
                            Ok(buf) => match postcard::from_bytes::<Req>(&buf) {
                                Ok(req) => handle(&repo, &key, &peer, req, &push_lock).await.unwrap_or_else(|e| Resp::Err(e.to_string())),
                                Err(_) => Resp::Err("malformed request".into()),
                            },
                            Err(_) => break,
                        }
                    }
                };
                let out = postcard::to_stdvec(&resp).unwrap_or_default();
                let _ = send.write_all(&out).await;
                let _ = send.finish();
            }
        });
    }
    Ok(())
}

fn auth(repo: &Repo, token: &str) -> Option<Token> {
    let tokens: Vec<Token> = repo.tokens().ok()?; // re-read every time so revocation takes effect immediately
    tokens.into_iter().find(|t| ct_eq(&t.token, token))
}

/// How a key appears in logs
pub fn key_label(t: &Token) -> String {
    if t.name.is_empty() { format!("key {}", &t.token[..8]) } else { t.name.clone() }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

async fn handle(repo: &Repo, key: &Token, peer: &EndpointId, req: Req, push_lock: &Mutex<()>) -> Result<Resp> {
    // hook output can contain secrets printed by a build: read-write keys only
    let need_rw = matches!(req, Req::Upload { .. } | Req::Push { .. } | Req::PushTag { .. } | Req::HookStatus { .. } | Req::HookLog { .. });
    if need_rw && key.role != "rw" {
        eprintln!("refused write from read-only {} (node {})", key_label(key), peer.fmt_short());
        bail!("this key is read-only (pull only)");
    }
    Ok(match req {
        Req::GetRef { branch } => Resp::Ref(repo.get_ref(&branch)?),
        Req::Fetch { want, haves, skip } => {
            check_hashes(&haves)?;
            if !repo.has(&want) {
                bail!("unknown commit {want}");
            }
            if skip == 0 {
                println!("pull by {} (node {}): {}", key_label(key), peer.fmt_short(), &want[..12]);
            }
            let haves: HashSet<String> = haves.into_iter().collect();
            let plan = pack::plan(repo, &want, &haves)?;
            let mut objects = vec![];
            let mut size = 0;
            let start = (skip as usize).min(plan.len());
            for it in &plan[start..] {
                let o = pack::encode(repo, it)?;
                size += o.size();
                objects.push(o);
                if size > BATCH_BYTES {
                    break; // the client asks again with a larger `skip`
                }
            }
            let done = start + objects.len() >= plan.len();
            Resp::Pack { z: pack::seal(&objects)?, count: objects.len() as u64, done }
        }
        Req::Missing { hashes } => {
            check_hashes(&hashes)?;
            Resp::Hashes(hashes.into_iter().filter(|h| !repo.has(h)).collect())
        }
        Req::Upload { z } => {
            for o in &pack::open(&z, MAX_MSG as u64)? {
                pack::apply(repo, o)?;
            }
            Resp::Ok
        }
        Req::ListTags => Resp::Tags(repo.tags()?),
        Req::HookStatus { branch, commit, offset } => {
            let v = crate::hook::view(repo, &branch, &commit, offset);
            Resp::Hook(HookView {
                state: v.state.into(),
                data: v.data,
                offset: v.offset,
                exit: v.exit,
                timed_out: v.timed_out,
                took_ms: v.took.as_millis() as u64,
                note: v.note,
            })
        }
        Req::HookLog { lines } => Resp::Text(crate::hook::tail(repo, lines.min(5000) as usize)),
        Req::PushTag { name, commit } => {
            let _g = push_lock.lock().await;
            valid_branch(&name)?;
            if !valid_hash(&commit) || !repo.has(&commit) {
                bail!("unknown commit for tag {name} — upload it first");
            }
            repo.verify_complete(&repo.reachable(&commit, &HashSet::new())?)?;
            match repo.get_tag(&name)? {
                Some(h) if h == commit => return Ok(Resp::Ok),
                Some(h) => bail!("tag {name} already exists here at {} (tags can't be moved)", &h[..12]),
                None => {}
            }
            repo.set_tag(&name, &commit)?;
            let rec = crate::store::PushRecord {
                time: now_secs(),
                key: key_label(key),
                node: peer.to_string(),
                branch: format!("tag {name}"),
                old: None,
                new: commit.clone(),
                commits: 0,
            };
            if let Err(e) = repo.append_pushlog(&rec) {
                eprintln!("warning: could not write pushlog: {e}");
            }
            println!("tag by {} (node {}): {name} -> {}", rec.key, peer.fmt_short(), &commit[..12]);
            crate::hook::spawn(
                repo.root.clone(),
                crate::hook::Event { kind: "tag", name, old: None, new: commit, key: rec.key, node: rec.node, checked_out: false },
            );
            Resp::Ok
        }
        Req::Push { branch, old, new } => {
            let _g = push_lock.lock().await;
            valid_branch(&branch)?;
            let cur = repo.get_ref(&branch)?;
            if cur != old {
                bail!("branch {branch} has changed on this machine — pull first");
            }
            // verify that all new commits and files are present and all paths are safe
            let commits = repo.history(&new, old.as_deref())?;
            if commits.is_empty() || commits[0] != new {
                bail!("missing commit");
            }
            if let Some(o) = &old
                && !repo.is_ancestor(o, &new)? {
                    bail!("not a fast-forward — pull first");
                }
            repo.verify_complete(&commits)?;
            if repo.head_branch()? == branch {
                if repo.merge_state()?.is_some() {
                    bail!("the receiving machine is in the middle of a merge — finish it there first");
                }
                // refuses if the push would overwrite or delete files edited on this machine
                repo.checkout_commit(&old, &new).map_err(|e| anyhow!("receiving machine: {e}"))?;
            }
            repo.set_ref(&branch, &new)?;
            let rec = crate::store::PushRecord {
                time: now_secs(),
                key: key_label(key),
                node: peer.to_string(),
                branch: branch.clone(),
                old: old.clone(),
                new: new.clone(),
                commits: commits.len(),
            };
            if let Err(e) = repo.append_pushlog(&rec) {
                eprintln!("warning: could not write pushlog: {e}");
            }
            println!(
                "push by {} (node {}): {branch} {} -> {} ({} commit(s))",
                rec.key,
                peer.fmt_short(),
                old.as_deref().map(|h| &h[..12]).unwrap_or("(new)"),
                &new[..12],
                commits.len()
            );
            let checked_out = repo.head_branch()? == branch;
            crate::hook::spawn(
                repo.root.clone(),
                crate::hook::Event { kind: "push", name: branch, old, new, key: rec.key, node: rec.node, checked_out },
            );
            Resp::Ok
        }
    })
}

// ---------- CLIENT ----------
pub struct Client {
    ep: Endpoint,
    conn: iroh::endpoint::Connection,
    token: String,
}

impl Client {
    /// `identity`: this clone's stable client key, so the server's logs show the same node ID
    /// for the same machine every time (None = a throwaway identity)
    pub async fn connect(key: &Key, addr: Option<SocketAddr>, identity: Option<iroh::SecretKey>) -> Result<Client> {
        let mut b = Endpoint::builder(presets::N0);
        if let Some(sk) = identity {
            b = b.secret_key(sk);
        }
        let ep = b.bind().await?;
        let mut target = EndpointAddr::new(key.id);
        if let Some(a) = addr {
            target = target.with_ip_addr(a);
        }
        let conn = tokio::time::timeout(std::time::Duration::from_secs(30), ep.connect(target, ALPN))
            .await
            .map_err(|_| anyhow!("could not reach the remote (is it offline?)"))?
            .context("could not reach the remote (is it offline?)")?;
        Ok(Client { ep, conn, token: key.token.clone() })
    }

    async fn call(&self, req: Req) -> Result<Resp> {
        let (mut send, mut recv) = self.conn.open_bi().await?;
        send.write_all(self.token.as_bytes()).await?; // 64 hex characters
        send.write_all(&postcard::to_stdvec(&req)?).await?;
        send.finish()?;
        let buf = recv.read_to_end(MAX_MSG).await?;
        match postcard::from_bytes::<Resp>(&buf)? {
            Resp::Err(e) => bail!("remote: {}", crate::store::clean(&e)),
            r => Ok(r),
        }
    }

    pub async fn get_ref(&self, branch: &str) -> Result<Option<String>> {
        match self.call(Req::GetRef { branch: branch.into() }).await? {
            Resp::Ref(r) => Ok(r.filter(|h| valid_hash(h))),
            _ => bail!("unexpected response"),
        }
    }

    /// Download everything needed for commit `want`. Objects arrive as full or delta zstd
    /// frames; each is decompressed (size-limited) and hash-verified before it is stored.
    pub async fn fetch(&self, repo: &Repo, want: &str) -> Result<()> {
        if repo.has(want) && repo.verify_complete(&[want.to_string()]).is_ok() {
            return Ok(());
        }
        let haves = repo.all_commits()?;
        let mut skip = 0u64;
        loop {
            let Resp::Pack { z, count, done } = self.call(Req::Fetch { want: want.into(), haves: haves.clone(), skip }).await? else {
                bail!("unexpected response")
            };
            let objects = pack::open(&z, MAX_MSG as u64)?;
            if objects.len() as u64 != count || (objects.is_empty() && !done) {
                bail!("remote sent a malformed batch");
            }
            for o in &objects {
                pack::apply(repo, o)?;
            }
            skip += count;
            if done {
                break;
            }
        }
        // the remote must have sent a complete history for `want`
        let haves_set: HashSet<String> = haves.into_iter().collect();
        let commits = repo.reachable(want, &haves_set)?;
        if commits.first().map(|c| c.as_str()) != Some(want) {
            bail!("remote did not send the requested commit");
        }
        repo.verify_complete(&commits)
    }

    pub async fn push(&self, repo: &Repo, branch: &str, old: Option<String>, new: &str) -> Result<()> {
        let haves: HashSet<String> = match &old {
            Some(o) => repo.history(o, None)?.into_iter().collect(),
            None => HashSet::new(),
        };
        self.upload(repo, new, &haves).await?;
        self.call(Req::Push { branch: branch.into(), old, new: new.into() }).await?;
        Ok(())
    }

    /// Upload whatever the server lacks for commit `new`, assuming it has `haves`
    async fn upload(&self, repo: &Repo, new: &str, haves: &HashSet<String>) -> Result<()> {
        let plan = pack::plan(repo, new, haves)?;
        let hashes: Vec<String> = plan.iter().map(|i| i.hash.clone()).collect();
        let Resp::Hashes(missing) = self.call(Req::Missing { hashes }).await? else { bail!("unexpected response") };
        let missing: HashSet<String> = missing.into_iter().collect();
        let mut batch = vec![];
        let mut size = 0;
        for it in plan.iter().filter(|i| missing.contains(&i.hash)) {
            let o = pack::encode(repo, it)?;
            size += o.size();
            batch.push(o);
            if size > BATCH_BYTES {
                self.call(Req::Upload { z: pack::seal(&std::mem::take(&mut batch))? }).await?;
                size = 0;
            }
        }
        if !batch.is_empty() {
            self.call(Req::Upload { z: pack::seal(&batch)? }).await?;
        }
        Ok(())
    }

    /// How the connection currently reaches the remote: a direct UDP path or a relay
    pub fn path(&self) -> String {
        let paths = self.conn.paths();
        for p in paths.iter() {
            if p.is_selected() {
                let rtt = p.rtt().as_millis();
                return match p.remote_addr() {
                    iroh::TransportAddr::Ip(a) => format!("direct {a} (rtt {rtt} ms)"),
                    iroh::TransportAddr::Relay(u) => format!("relay {u} (rtt {rtt} ms)"),
                    other => format!("{other:?} (rtt {rtt} ms)"),
                };
            }
        }
        "unknown".into()
    }

    pub fn is_direct(&self) -> bool {
        self.conn.paths().iter().any(|p| p.is_selected() && p.is_ip())
    }

    /// One authenticated request/response round trip
    pub async fn ping(&self) -> Result<std::time::Duration> {
        let t = std::time::Instant::now();
        self.call(Req::GetRef { branch: "main".into() }).await?;
        Ok(t.elapsed())
    }

    pub async fn hook_status(&self, branch: &str, commit: &str, offset: u64) -> Result<HookView> {
        match self.call(Req::HookStatus { branch: branch.into(), commit: commit.into(), offset }).await? {
            Resp::Hook(v) => Ok(v),
            _ => bail!("unexpected response"),
        }
    }

    pub async fn hook_log(&self, lines: u32) -> Result<String> {
        match self.call(Req::HookLog { lines }).await {
            Ok(Resp::Text(t)) => Ok(t),
            Ok(_) => bail!("unexpected response"),
            Err(e) if e.to_string().contains("malformed request") => bail!("the remote runs an older pvc without remote hook logs — update it"),
            Err(e) => Err(e),
        }
    }

    pub async fn list_tags(&self) -> Result<Vec<(String, String)>> {
        match self.call(Req::ListTags).await {
            Ok(Resp::Tags(t)) => Ok(t.into_iter().filter(|(n, h)| valid_branch(n).is_ok() && valid_hash(h)).collect()),
            Ok(_) => bail!("unexpected response"),
            Err(e) if e.to_string().contains("malformed request") => bail!("the remote runs an older pvc without tag support — update it"),
            Err(e) => Err(e),
        }
    }

    /// Send a tag (and any objects the server lacks). `haves`: commits the server is known to have.
    pub async fn push_tag(&self, repo: &Repo, name: &str, commit: &str, haves: &HashSet<String>) -> Result<()> {
        self.upload(repo, commit, haves).await?;
        self.call(Req::PushTag { name: name.into(), commit: commit.into() }).await?;
        Ok(())
    }

    pub async fn close(self) {
        self.conn.close(0u32.into(), b"bye");
        self.ep.close().await;
    }
}

#[cfg(test)]
mod attack_tests {
    use super::*;
    use crate::pack::WireObj;
    use crate::store::{Commit, KIND_DIR, KIND_FILE, TreeEnt, compress, compress_delta, encode_commit, encode_tree, hash};
    use iroh::endpoint::RelayMode;

    async fn local_ep(sk: Option<iroh::SecretKey>, alpn: bool) -> Endpoint {
        let mut b = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).clear_ip_transports().bind_addr("127.0.0.1:0").unwrap();
        if let Some(sk) = sk {
            b = b.secret_key(sk);
        }
        if alpn {
            b = b.alpns(vec![ALPN.to_vec()]);
        }
        b.bind().await.unwrap()
    }

    struct Env {
        dir: std::path::PathBuf,
        conn: iroh::endpoint::Connection,
        rw: String,
        ro: String,
        _client: Endpoint,
    }

    async fn setup(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("pvcnet-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Repo::init(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        repo.commit("init").unwrap();
        let (rw, ro) = (new_token(), new_token());
        repo.save_tokens(&[Token { token: rw.clone(), role: "rw".into(), name: "tester-rw".into() }, Token { token: ro.clone(), role: "ro".into(), name: String::new() }]).unwrap();
        let server = local_ep(Some(repo.secret_key().unwrap()), true).await;
        let addr = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
        tokio::spawn(accept_loop(server, repo));
        let client = local_ep(None, false).await;
        let conn = client.connect(addr, ALPN).await.unwrap();
        Env { dir, conn, rw, ro, _client: client }
    }

    async fn raw(conn: &iroh::endpoint::Connection, token: &str, payload: &[u8]) -> Resp {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(token.as_bytes()).await.unwrap();
        let _ = send.write_all(payload).await;
        let _ = send.finish();
        postcard::from_bytes(&recv.read_to_end(MAX_MSG).await.unwrap()).unwrap()
    }
    async fn call(conn: &iroh::endpoint::Connection, token: &str, req: Req) -> Resp {
        raw(conn, token, &postcard::to_stdvec(&req).unwrap()).await
    }
    fn is_err(r: &Resp) -> bool {
        matches!(r, Resp::Err(_))
    }

    #[tokio::test]
    async fn wrong_token_rejected_without_reading_body() {
        let e = setup("wrongtoken").await;
        let wrong = new_token();
        let t = std::time::Instant::now();
        // 64 MB body: the server must reject after the 64-byte token without reading the rest
        let (mut send, mut recv) = e.conn.open_bi().await.unwrap();
        send.write_all(wrong.as_bytes()).await.unwrap();
        let big = vec![0u8; 64 * 1024 * 1024];
        let writer = tokio::spawn(async move {
            let _ = send.write_all(&big).await;
        });
        let resp: Resp = postcard::from_bytes(&recv.read_to_end(1024).await.unwrap()).unwrap();
        assert!(matches!(resp, Resp::Err(ref m) if m.contains("invalid key")));
        assert!(t.elapsed().as_secs() < 5);
        writer.abort();
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn garbage_and_truncated_requests_do_not_crash_server() {
        let e = setup("garbage").await;
        let before = head(&e).await;
        let mut seed = 1u64;
        for i in 0..200 {
            let len = (i * 37) % 600;
            let junk: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            // junk is either rejected, or happens to decode as a harmless read-only request
            let r = raw(&e.conn, &e.rw, &junk).await;
            assert!(is_err(&r) || matches!(r, Resp::Tags(_) | Resp::Ref(_) | Resp::Hashes(_) | Resp::Pack { .. }), "junk {i} caused a write");
        }
        // huge length prefix (Upload with a Vec of length 2^63)
        let mut huge = vec![4u8];
        huge.extend([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        assert!(is_err(&raw(&e.conn, &e.rw, &huge).await));
        // the server is still alive, and nothing changed
        assert_eq!(head(&e).await, before);
        assert!(matches!(call(&e.conn, &e.rw, Req::ListTags).await, Resp::Tags(ref t) if t.is_empty()));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    fn full(data: &[u8]) -> (String, WireObj) {
        let h = hash(data);
        (h.clone(), WireObj::Full { hash: h, z: compress(data).unwrap() })
    }
    fn tree_obj(ents: Vec<(&str, u8, &str)>) -> Vec<u8> {
        encode_tree(&ents.into_iter().map(|(n, k, h)| TreeEnt { name: n.into(), kind: k, hash: h.into() }).collect::<Vec<_>>())
    }
    fn commit_obj(parent: Option<String>, tree: &str) -> Vec<u8> {
        encode_commit(&Commit { parent, merge: None, message: "evil".into(), time: 0, tree: tree.into() })
    }
    async fn head(e: &Env) -> String {
        let Resp::Ref(Some(h)) = call(&e.conn, &e.rw, Req::GetRef { branch: "main".into() }).await else { panic!() };
        h
    }
    /// Upload `objs` then try to push `commit` on top of the current head
    async fn try_push(e: &Env, objs: Vec<WireObj>, commit: &str) -> Resp {
        let h = head(e).await;
        let up = call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&objs).unwrap() }).await;
        if is_err(&up) {
            return up;
        }
        call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: Some(h), new: commit.into() }).await
    }

    #[tokio::test]
    async fn read_only_token_cannot_write() {
        let e = setup("ro").await;
        assert!(matches!(call(&e.conn, &e.ro, Req::GetRef { branch: "main".into() }).await, Resp::Ref(Some(_))));
        assert!(matches!(call(&e.conn, &e.ro, Req::Fetch { want: head(&e).await, haves: vec![], skip: 0 }).await, Resp::Pack { .. }));
        assert!(is_err(&call(&e.conn, &e.ro, Req::Upload { z: pack::seal(&vec![full(b"x").1]).unwrap() }).await));
        assert!(is_err(&call(&e.conn, &e.ro, Req::Push { branch: "main".into(), old: None, new: hash(b"x") }).await));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn rw_token_cannot_escape_repo_or_touch_pvc_dir() {
        let e = setup("escape").await;
        let before = head(&e).await;
        let (bh, blob) = full(b"{\"evil\":true}");
        // names a tree object must never contain
        for evil_name in ["..", ".", ".PVC", ".pvc", ".Pvc.", ".git", "a/b", "/etc", "x\u{1b}[2J", ""] {
            for kind in [KIND_FILE, KIND_DIR] {
                let inner = tree_obj(vec![("tokens.json", KIND_FILE, &bh)]);
                let inner_h = hash(&inner);
                let target = if kind == KIND_DIR { inner_h.clone() } else { bh.clone() };
                let root = tree_obj(vec![(evil_name, kind, &target)]);
                let c = commit_obj(Some(before.clone()), &hash(&root));
                let objs = vec![full(b"{\"evil\":true}").1, full(&inner).1, full(&root).1, full(&c).1];
                let r = try_push(&e, objs, &hash(&c)).await;
                assert!(is_err(&r), "push with name {evil_name:?} (kind {kind}) must be rejected");
            }
        }
        let _ = blob;
        let toks: Vec<Token> = serde_json::from_slice(&std::fs::read(e.dir.join(".pvc/tokens.json")).unwrap()).unwrap();
        assert_eq!(toks.len(), 2);
        assert_eq!(head(&e).await, before);
        // wrong hash (full and delta), bad branch name, bad hashes
        let (h, _) = full(b"a");
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![WireObj::Full { hash: h.clone(), z: compress(b"b").unwrap() }]).unwrap() }).await));
        let base = hash(b"hello");
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![WireObj::Delta { hash: hash(b"zzz"), base: base.clone(), z: compress_delta(b"other", b"hello").unwrap() }]).unwrap() }).await));
        // delta against a base the server doesn't have
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![WireObj::Delta { hash: hash(b"q"), base: hash(b"nope"), z: compress_delta(b"q", b"nope").unwrap() }]).unwrap() }).await));
        assert!(is_err(&call(&e.conn, &e.rw, Req::GetRef { branch: "../tokens.json".into() }).await));
        assert!(is_err(&call(&e.conn, &e.rw, Req::Missing { hashes: vec!["../../tokens.json".into()] }).await));
        assert!(is_err(&call(&e.conn, &e.rw, Req::Fetch { want: "../x".into(), haves: vec![], skip: 0 }).await));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn rejects_bombs_and_non_canonical_trees() {
        let e = setup("bombs").await;
        let before = head(&e).await;
        // 1. decompression bomb: 300 MB of zeros compresses to ~10 KB
        let zeros = vec![0u8; 300 * 1024 * 1024];
        let bomb = WireObj::Full { hash: hash(&zeros), z: compress(&zeros).unwrap() };
        drop(zeros);
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![bomb]).unwrap() }).await));
        // 1b. batch bomb: a sealed batch that inflates past the message limit
        let big = vec![0u8; 300 * 1024 * 1024];
        let sealed = pack::seal(&[WireObj::Raw { hash: hash(&big), data: big }]).unwrap();
        assert!(sealed.len() < 1024 * 1024);
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: sealed }).await));
        // 1c. raw object whose hash doesn't match
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&[WireObj::Raw { hash: hash(b"a"), data: b"b".to_vec() }]).unwrap() }).await));
        // 2. tree bomb: each level references the previous level twice -> 2^40 files
        let (fh, f) = full(b"x");
        let mut objs = vec![f];
        let mut prev = tree_obj(vec![("a", KIND_FILE, &fh), ("b", KIND_FILE, &fh)]);
        for _ in 0..40 {
            let h = hash(&prev);
            objs.push(full(&prev).1);
            prev = tree_obj(vec![("a", KIND_DIR, &h), ("b", KIND_DIR, &h)]);
        }
        objs.push(full(&prev).1);
        let c = commit_obj(Some(before.clone()), &hash(&prev));
        objs.push(full(&c).1);
        let t = std::time::Instant::now();
        let r = try_push(&e, objs, &hash(&c)).await;
        assert!(is_err(&r), "tree bomb must be rejected");
        assert!(t.elapsed().as_secs() < 30);
        // 3. unsorted / duplicate entries
        for ents in [vec![("b", KIND_FILE, fh.as_str()), ("a", KIND_FILE, &fh)], vec![("a", KIND_FILE, fh.as_str()), ("a", KIND_FILE, &fh)]] {
            let t = tree_obj(ents);
            let c = commit_obj(Some(before.clone()), &hash(&t));
            assert!(is_err(&try_push(&e, vec![full(b"x").1, full(&t).1, full(&c).1], &hash(&c)).await));
        }
        // 4. empty sub-directory, unknown kind
        let empty = tree_obj(vec![]);
        let t = tree_obj(vec![("d", KIND_DIR, &hash(&empty))]);
        let c = commit_obj(Some(before.clone()), &hash(&t));
        assert!(is_err(&try_push(&e, vec![full(&empty).1, full(&t).1, full(&c).1], &hash(&c)).await));
        let t = tree_obj(vec![("f", 7, &fh)]);
        let c = commit_obj(Some(before.clone()), &hash(&t));
        assert!(is_err(&try_push(&e, vec![full(b"x").1, full(&t).1, full(&c).1], &hash(&c)).await));
        assert_eq!(head(&e).await, before);
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn push_must_be_fast_forward_and_complete() {
        let e = setup("ff").await;
        let before = head(&e).await;
        let (fh, f) = full(b"x");
        let t = tree_obj(vec![("b.txt", KIND_FILE, &fh)]);
        // history rewrite: commit without the current head as ancestor
        let c = commit_obj(None, &hash(&t));
        call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![f, full(&t).1, full(&c).1]).unwrap() }).await;
        assert!(is_err(&call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: Some(before.clone()), new: hash(&c) }).await));
        // stale `old`
        assert!(is_err(&call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: None, new: hash(&c) }).await));
        // commit referencing a file that was never uploaded
        let t2 = tree_obj(vec![("c.txt", KIND_FILE, &hash(b"never uploaded"))]);
        let c2 = commit_obj(Some(before.clone()), &hash(&t2));
        assert!(is_err(&try_push(&e, vec![full(&t2).1, full(&c2).1], &hash(&c2)).await));
        assert_eq!(head(&e).await, before);
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn successful_push_is_logged_with_key_name_and_node() {
        let e = setup("pushlog").await;
        let before = head(&e).await;
        let (fh, f) = full(b"new file");
        let t = tree_obj(vec![("a.txt", KIND_FILE, &hash(b"hello")), ("b.txt", KIND_FILE, &fh)]);
        let c = commit_obj(Some(before.clone()), &hash(&t));
        let r = try_push(&e, vec![f, full(&t).1, full(&c).1], &hash(&c)).await;
        assert!(matches!(r, Resp::Ok), "valid push accepted");
        let log = Repo { root: e.dir.clone() }.pushlog().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].key, "tester-rw");
        assert_eq!(log[0].node, e._client.id().to_string());
        assert_eq!((log[0].old.as_deref(), log[0].new.as_str(), log[0].commits), (Some(before.as_str()), hash(&c).as_str(), 1));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn tags_sync_rules() {
        let e = setup("tags").await;
        let h = head(&e).await;
        // list empty, ro can list but not create
        assert!(matches!(call(&e.conn, &e.ro, Req::ListTags).await, Resp::Tags(ref t) if t.is_empty()));
        assert!(is_err(&call(&e.conn, &e.ro, Req::PushTag { name: "v1".into(), commit: h.clone() }).await));
        // rw creates; same again is a no-op; moving it is refused
        assert!(matches!(call(&e.conn, &e.rw, Req::PushTag { name: "v1".into(), commit: h.clone() }).await, Resp::Ok));
        assert!(matches!(call(&e.conn, &e.rw, Req::PushTag { name: "v1".into(), commit: h.clone() }).await, Resp::Ok));
        let (fh, f) = full(b"z");
        let t = tree_obj(vec![("z.txt", KIND_FILE, &fh)]);
        let c = commit_obj(Some(h.clone()), &hash(&t));
        call(&e.conn, &e.rw, Req::Upload { z: pack::seal(&vec![f, full(&t).1, full(&c).1]).unwrap() }).await;
        assert!(is_err(&call(&e.conn, &e.rw, Req::PushTag { name: "v1".into(), commit: hash(&c) }).await));
        // unknown commit, bad names
        assert!(is_err(&call(&e.conn, &e.rw, Req::PushTag { name: "v2".into(), commit: hash(b"nope") }).await));
        for bad in ["../x", "a/b", ".hidden", ""] {
            assert!(is_err(&call(&e.conn, &e.rw, Req::PushTag { name: bad.into(), commit: h.clone() }).await), "{bad}");
        }
        assert!(matches!(call(&e.conn, &e.rw, Req::ListTags).await, Resp::Tags(ref t) if t == &vec![("v1".to_string(), h.clone())]));
        let log = Repo { root: e.dir.clone() }.pushlog().unwrap();
        assert_eq!(log.iter().filter(|r| r.branch == "tag v1").count(), 1);
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_push_triggers_post_push_hook() {
        use std::os::unix::fs::PermissionsExt;
        let e = setup("hookpush").await;
        let hooks = e.dir.join(".pvc/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let out = e.dir.join(".pvc/hook-ran.txt");
        std::fs::write(hooks.join("post-push"), format!("#!/bin/sh\necho \"$PVC_BRANCH $PVC_KEY_NAME $PVC_CHECKED_OUT $PVC_NEW\" > {}\n", out.display())).unwrap();
        std::fs::set_permissions(hooks.join("post-push"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = head(&e).await;
        let (fh, f) = full(b"deployed");
        let t = tree_obj(vec![("a.txt", KIND_FILE, &hash(b"hello")), ("b.txt", KIND_FILE, &fh)]);
        let c = commit_obj(Some(before), &hash(&t));
        assert!(matches!(try_push(&e, vec![f, full(&t).1, full(&c).1], &hash(&c)).await, Resp::Ok));
        // the hook runs in the background: wait for it
        let mut got = String::new();
        for _ in 0..50 {
            if let Ok(s) = std::fs::read_to_string(&out) {
                got = s;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(got.trim(), format!("main tester-rw 1 {}", hash(&c)));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn client_can_follow_hook_output_live() {
        use std::os::unix::fs::PermissionsExt;
        let e = setup("hookfollow").await;
        let push = |content: &'static [u8]| {
            let e = &e;
            async move {
                let before = head(e).await;
                let (fh, f) = full(content);
                let t = tree_obj(vec![("a.txt", KIND_FILE, &hash(b"hello")), ("b.txt", KIND_FILE, &fh)]);
                let c = commit_obj(Some(before), &hash(&t));
                assert!(matches!(try_push(e, vec![f, full(&t).1, full(&c).1], &hash(&c)).await, Resp::Ok));
                hash(&c)
            }
        };
        // no hook: the client learns that right away
        let c0 = push(b"v0").await;
        let Resp::Hook(v) = call(&e.conn, &e.rw, Req::HookStatus { branch: "main".into(), commit: c0, offset: 0 }).await else { panic!() };
        assert_eq!(v.state, "none");
        // a hook that prints over time and fails
        let hooks = e.dir.join(".pvc/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("post-push"), "#!/bin/sh\necho step1\nsleep 0.4\necho step2 >&2\nsleep 0.4\necho step3\nexit 4\n").unwrap();
        std::fs::set_permissions(hooks.join("post-push"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let c1 = push(b"v1").await;
        // read-only keys can't see hook output
        assert!(is_err(&call(&e.conn, &e.ro, Req::HookStatus { branch: "main".into(), commit: c1.clone(), offset: 0 }).await));
        assert!(is_err(&call(&e.conn, &e.ro, Req::HookLog { lines: 10 }).await));
        let (mut offset, mut out, mut polls, mut saw_running) = (0u64, Vec::new(), 0, false);
        let fin = loop {
            let Resp::Hook(v) = call(&e.conn, &e.rw, Req::HookStatus { branch: "main".into(), commit: c1.clone(), offset }).await else { panic!() };
            saw_running |= v.state == "running";
            out.extend_from_slice(&v.data);
            offset = v.offset;
            if v.state == "done" {
                break v;
            }
            polls += 1;
            assert!(polls < 200, "hook never finished");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(saw_running, "output should be visible while the hook runs");
        assert_eq!(String::from_utf8_lossy(&out), "step1\nstep2\nstep3\n");
        assert_eq!((fin.exit, fin.timed_out), (Some(4), false));
        // the remote log has it too
        let Resp::Text(log) = call(&e.conn, &e.rw, Req::HookLog { lines: 50 }).await else { panic!() };
        assert!(log.contains("step3") && log.contains("FAILED (exit 4)"), "{log}");
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[test]
    fn decode_key_never_panics() {
        for s in ["", "a", "!!!!", &"a".repeat(103), &"z".repeat(500), "уникод", "aaaaaaaa========"] {
            let _ = decode_key(s);
        }
    }
}
