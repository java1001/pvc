//! Network protocol: QUIC over iroh (end-to-end encrypted, NAT traversal, relay fallback).
//! One request per stream: the client sends a 64-byte token + Req, the server replies with Resp.
use crate::store::{Repo, Token, valid_branch, valid_hash};
use anyhow::{Context, Result, anyhow, bail};
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::presets};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const ALPN: &[u8] = b"pvc/2";
const MAX_MSG: usize = 256 * 1024 * 1024;
const BATCH_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
enum Req {
    GetRef { branch: String },
    /// commits reachable from `want`, stopping at commits the client already has
    GetCommits { want: String, haves: Vec<String> },
    GetObjects { hashes: Vec<String> },
    Missing { hashes: Vec<String> },
    Upload { objects: Vec<(String, Vec<u8>)> },
    Push { branch: String, old: Option<String>, new: String },
}

#[derive(Serialize, Deserialize)]
enum Resp {
    Err(String),
    Ref(Option<String>),
    Hashes(Vec<String>),
    Objects(Vec<(String, Vec<u8>)>),
    Ok,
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
                let role = std::str::from_utf8(&tok).ok().and_then(|t| auth(&repo, t));
                let resp = match role {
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
                    Some(role) => {
                        fails.lock().await.remove(&peer);
                        match recv.read_to_end(MAX_MSG).await {
                            Ok(buf) => match postcard::from_bytes::<Req>(&buf) {
                                Ok(req) => handle(&repo, &role, req, &push_lock).await.unwrap_or_else(|e| Resp::Err(e.to_string())),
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

fn auth(repo: &Repo, token: &str) -> Option<String> {
    let tokens: Vec<Token> = repo.tokens().ok()?; // re-read every time so revocation takes effect immediately
    tokens.into_iter().find(|t| ct_eq(&t.token, token)).map(|t| t.role)
}

async fn handle(repo: &Repo, role: &str, req: Req, push_lock: &Mutex<()>) -> Result<Resp> {
    let need_rw = matches!(req, Req::Upload { .. } | Req::Push { .. });
    if need_rw && role != "rw" {
        bail!("this key is read-only (pull only)");
    }
    Ok(match req {
        Req::GetRef { branch } => Resp::Ref(repo.get_ref(&branch)?),
        Req::GetCommits { want, haves } => {
            if !repo.has(&want) {
                bail!("unknown commit {want}");
            }
            let haves: std::collections::HashSet<String> = haves.into_iter().collect();
            let out = repo.reachable(&want, &haves)?;
            Resp::Hashes(out)
        }
        Req::GetObjects { hashes } => {
            let mut out = vec![];
            let mut size = 0;
            for h in hashes {
                let d = repo.read_obj(&h)?;
                size += d.len();
                out.push((h, d));
                if size > BATCH_BYTES {
                    break; // the client will ask for the rest
                }
            }
            Resp::Objects(out)
        }
        Req::Missing { hashes } => Resp::Hashes(hashes.into_iter().filter(|h| !repo.has(h)).collect()),
        Req::Upload { objects } => {
            for (h, d) in objects {
                repo.put_verified(&h, &d)?;
            }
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
            for c in &commits {
                let cm = repo.read_commit(c)?;
                for p in cm.parent.iter().chain(cm.merge.iter()) {
                    if !repo.has(p) {
                        bail!("missing parent commit");
                    }
                }
                for e in cm.tree.values() {
                    if !repo.has(&e.hash) {
                        bail!("missing file data");
                    }
                }
            }
            if repo.head_branch()? == branch {
                if !repo.is_clean()? {
                    bail!("the receiving machine has uncommitted changes — refusing to overwrite");
                }
                repo.checkout(&repo.tree_of(&old)?, &repo.tree_of(&Some(new.clone()))?)?;
            }
            repo.set_ref(&branch, &new)?;
            println!("received push: {branch} -> {}", &new[..12]);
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
    pub async fn connect(key: &Key, addr: Option<SocketAddr>) -> Result<Client> {
        let ep = Endpoint::bind(presets::N0).await?;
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

    /// Download missing objects into the local repo (each one hash-verified)
    async fn fetch_objects(&self, repo: &Repo, mut want: Vec<String>) -> Result<()> {
        want.retain(|h| !repo.has(h));
        while !want.is_empty() {
            let Resp::Objects(objs) = self.call(Req::GetObjects { hashes: want.clone() }).await? else { bail!("unexpected response") };
            let before = want.len();
            for (h, d) in &objs {
                // accept only objects we asked for, and only if the hash matches
                if want.contains(h) {
                    repo.put_verified(h, d)?;
                }
            }
            want.retain(|h| !repo.has(h));
            if want.len() == before {
                bail!("remote did not return the requested data");
            }
        }
        Ok(())
    }

    /// Download everything needed for commit `want`
    pub async fn fetch(&self, repo: &Repo, want: &str, local: Option<&str>) -> Result<()> {
        let haves = match local {
            Some(h) => repo.history(h, None)?,
            None => vec![],
        };
        let Resp::Hashes(commits) = self.call(Req::GetCommits { want: want.into(), haves }).await? else { bail!("unexpected response") };
        self.fetch_objects(repo, commits.clone()).await?;
        let blobs = repo.objects_for(&commits)?;
        self.fetch_objects(repo, blobs).await
    }

    pub async fn push(&self, repo: &Repo, branch: &str, old: Option<String>, new: &str) -> Result<()> {
        let commits = repo.history(new, old.as_deref())?;
        let all = repo.objects_for(&commits)?;
        let Resp::Hashes(missing) = self.call(Req::Missing { hashes: all }).await? else { bail!("unexpected response") };
        let mut batch = vec![];
        let mut size = 0;
        for h in missing {
            let d = repo.read_obj(&h)?;
            size += d.len();
            batch.push((h, d));
            if size > BATCH_BYTES {
                self.call(Req::Upload { objects: std::mem::take(&mut batch) }).await?;
                size = 0;
            }
        }
        if !batch.is_empty() {
            self.call(Req::Upload { objects: batch }).await?;
        }
        self.call(Req::Push { branch: branch.into(), old, new: new.into() }).await?;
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
    use crate::store::{Commit, Entry, Tree, hash};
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
        repo.save_tokens(&[Token { token: rw.clone(), role: "rw".into() }, Token { token: ro.clone(), role: "ro".into() }]).unwrap();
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
            assert!(is_err(&raw(&e.conn, &e.rw, &junk).await));
        }
        // huge length prefix (Upload with a Vec of length 2^63)
        let mut huge = vec![4u8];
        huge.extend([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        assert!(is_err(&raw(&e.conn, &e.rw, &huge).await));
        // the server is still alive
        assert!(matches!(call(&e.conn, &e.rw, Req::GetRef { branch: "main".into() }).await, Resp::Ref(Some(_))));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn read_only_token_cannot_write() {
        let e = setup("ro").await;
        assert!(matches!(call(&e.conn, &e.ro, Req::GetRef { branch: "main".into() }).await, Resp::Ref(Some(_))));
        assert!(is_err(&call(&e.conn, &e.ro, Req::Upload { objects: vec![(hash(b"x"), b"x".to_vec())] }).await));
        assert!(is_err(&call(&e.conn, &e.ro, Req::Push { branch: "main".into(), old: None, new: hash(b"x") }).await));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn rw_token_cannot_escape_repo_or_touch_pvc_dir() {
        let e = setup("escape").await;
        let Resp::Ref(Some(head)) = call(&e.conn, &e.rw, Req::GetRef { branch: "main".into() }).await else { panic!() };
        let blob = b"{\"evil\":true}".to_vec();
        for evil_path in ["../outside.txt", ".PVC/tokens.json", ".pvc/tokens.json", "/tmp/x", "a/../../x", ".Pvc./refs/main"] {
            let mut tree = Tree::new();
            tree.insert(evil_path.into(), Entry { hash: hash(&blob), exec: false });
            let c = serde_json::to_vec(&Commit { parent: Some(head.clone()), merge: None, message: "evil".into(), time: 0, tree }).unwrap();
            let ch = hash(&c);
            assert!(matches!(call(&e.conn, &e.rw, Req::Upload { objects: vec![(hash(&blob), blob.clone()), (ch.clone(), c)] }).await, Resp::Ok));
            let r = call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: Some(head.clone()), new: ch }).await;
            assert!(is_err(&r), "push with path {evil_path} must be rejected");
        }
        // tokens.json intact, branch unchanged
        let toks: Vec<Token> = serde_json::from_slice(&std::fs::read(e.dir.join(".pvc/tokens.json")).unwrap()).unwrap();
        assert_eq!(toks.len(), 2);
        assert!(matches!(call(&e.conn, &e.rw, Req::GetRef { branch: "main".into() }).await, Resp::Ref(Some(h)) if h == head));
        // wrong object hash, bad branch name, bad hash
        assert!(is_err(&call(&e.conn, &e.rw, Req::Upload { objects: vec![(hash(b"a"), b"b".to_vec())] }).await));
        assert!(is_err(&call(&e.conn, &e.rw, Req::GetRef { branch: "../tokens.json".into() }).await));
        assert!(is_err(&call(&e.conn, &e.rw, Req::GetObjects { hashes: vec!["../../tokens.json".into()] }).await));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[tokio::test]
    async fn push_must_be_fast_forward_and_complete() {
        let e = setup("ff").await;
        let Resp::Ref(Some(head)) = call(&e.conn, &e.rw, Req::GetRef { branch: "main".into() }).await else { panic!() };
        // commit that doesn't descend from head (parent = None) -> rejected
        let blob = b"x".to_vec();
        let mut tree = Tree::new();
        tree.insert("b.txt".into(), Entry { hash: hash(&blob), exec: false });
        let c = serde_json::to_vec(&Commit { parent: None, merge: None, message: "rewrite history".into(), time: 0, tree: tree.clone() }).unwrap();
        let ch = hash(&c);
        call(&e.conn, &e.rw, Req::Upload { objects: vec![(hash(&blob), blob.clone()), (ch.clone(), c)] }).await;
        assert!(is_err(&call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: Some(head.clone()), new: ch.clone() }).await));
        // `old` doesn't match the current ref -> rejected
        assert!(is_err(&call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: None, new: ch }).await));
        // commit referencing a file that was never uploaded -> rejected
        let mut t2 = Tree::new();
        t2.insert("c.txt".into(), Entry { hash: hash(b"never uploaded"), exec: false });
        let c2 = serde_json::to_vec(&Commit { parent: Some(head.clone()), merge: None, message: "m".into(), time: 0, tree: t2 }).unwrap();
        let c2h = hash(&c2);
        call(&e.conn, &e.rw, Req::Upload { objects: vec![(c2h.clone(), c2)] }).await;
        assert!(is_err(&call(&e.conn, &e.rw, Req::Push { branch: "main".into(), old: Some(head.clone()), new: c2h }).await));
        let _ = std::fs::remove_dir_all(&e.dir);
    }

    #[test]
    fn decode_key_never_panics() {
        for s in ["", "a", "!!!!", &"a".repeat(103), &"z".repeat(500), "уникод", "aaaaaaaa========"] {
            let _ = decode_key(s);
        }
    }
}
