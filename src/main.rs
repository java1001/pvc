mod diff;
mod merge;
mod net;
mod pack;
mod store;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use store::{Repo, Token};

#[derive(Parser)]
#[command(name = "pvc", version, about = "Peer version control — sync source code between your machines with a single key")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a repo in the current directory and print a KEY
    Init,
    /// Let other machines pull from / push to this one
    Serve {
        /// Fixed UDP port (optional; useful for servers and LANs)
        #[arg(long)]
        port: Option<u16>,
    },
    /// Connect this directory to the machine that issued KEY
    Connect {
        /// The KEY (or set PVC_KEY so it doesn't end up in your shell history)
        #[arg(long, env = "PVC_KEY", hide_env_values = true)]
        key: String,
        /// Direct address ip:port (optional; skips discovery)
        #[arg(long)]
        addr: Option<SocketAddr>,
    },
    /// Fetch and update from the remote (merges if both sides changed)
    Pull { branch: Option<String> },
    /// Send your commits to the remote
    Push { branch: Option<String> },
    /// Record changes: everything, or only the given files/directories
    ///
    ///   pvc commit -m "msg"                 everything that changed
    ///   pvc commit -m "msg" a.py src/       only these files/directories
    #[command(verbatim_doc_comment)]
    Commit {
        #[arg(short, long)]
        message: String,
        /// Only commit these files/directories (default: everything)
        paths: Vec<String>,
    },
    /// Show changed files
    Status,
    /// Compare two versions
    ///
    ///   pvc diff                 working tree vs last commit
    ///   pvc diff a1b2            commit a1b2 vs working tree
    ///   pvc diff a1b2 c3d4       commit vs commit (branches and HEAD~2 work too)
    ///   pvc diff --remote        local vs remote (changes nothing locally)
    #[command(verbatim_doc_comment)]
    Diff {
        /// Base revision (default: last commit)
        from: Option<String>,
        /// Target revision (default: working tree)
        to: Option<String>,
        /// Compare with the remote's version
        #[arg(long)]
        remote: bool,
        /// Only show insertions/deletions per file
        #[arg(long)]
        stat: bool,
        /// Limit to these files/directories
        #[arg(last = true)]
        paths: Vec<String>,
    },
    /// Show commit history
    Log,
    /// Merge a branch/commit into the current branch (or --abort an unfinished merge)
    Merge {
        target: Option<String>,
        #[arg(long)]
        abort: bool,
    },
    /// Undo a commit, or go back to an earlier version — always as a new commit
    ///
    ///   pvc revert HEAD                 undo the last commit
    ///   pvc revert a1b2c3               undo one earlier commit (keeps later ones)
    ///   pvc revert --to a1b2c3          make all files match version a1b2c3
    ///   pvc revert --to HEAD~3 app.py   restore only app.py from 3 commits ago
    #[command(verbatim_doc_comment)]
    Revert {
        /// Without --to: the commit to undo. With --to: files/directories to restore
        args: Vec<String>,
        /// Make the files match this earlier version instead
        #[arg(long)]
        to: Option<String>,
        /// Commit message (default: generated)
        #[arg(short, long)]
        message: Option<String>,
    },
    /// Switch branch (creating it if needed)
    Switch { branch: String },
    /// Show who pushed what to this machine (newest first)
    Pushlog {
        /// How many entries to show
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
    },
    /// Manage access keys
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// List keys
    List,
    /// Create a new key (--ro = pull only)
    Add {
        /// Label shown in server logs and `pvc pushlog`, e.g. laptop-hanh
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        ro: bool,
    },
    /// Revoke a key by its name, or by the first 8+ characters of its token
    Revoke { name_or_prefix: String },
}

#[derive(Serialize, Deserialize)]
struct Remote {
    key: String,
    addr: Option<SocketAddr>,
}

#[tokio::main]
async fn main() {
    // don't panic when the pipe closes early (`pvc diff | head`)
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Init => {
            let repo = Repo::init(&std::env::current_dir()?)?;
            let key = add_key(&repo, false, Some("owner"))?;
            println!("Repository created. Read-write KEY for other machines to connect:\n\n  {key}\n");
            println!("Next: `pvc commit -m \"init\"`, then `pvc serve`");
        }
        Cmd::Serve { port } => net::serve(Repo::find()?, port).await?,
        Cmd::Connect { key, addr } => {
            let k = net::decode_key(&key)?;
            // verify connection + key first, only then create the repo
            let c = net::Client::connect(&k, addr, None).await?;
            let existing = Repo::find().ok();
            let branch = match &existing { Some(r) => r.head_branch()?, None => "main".into() };
            let main_ref = c.get_ref(&branch).await?;
            c.close().await;
            let repo = match existing {
                Some(r) => r,
                None => Repo::init(&std::env::current_dir()?)?,
            };
            store::write_private(&repo.dir().join("remote.json"), &serde_json::to_vec(&Remote { key, addr })?)?;
            println!("Connected to node {}.", k.id.fmt_short());
            match main_ref {
                Some(h) => println!("Remote has branch {} @ {}. Run `pvc pull`.", repo.head_branch()?, &h[..12]),
                None => println!("Remote has no commits yet."),
            }
        }
        Cmd::Pull { branch } => {
            let repo = Repo::find()?;
            repo.ensure_not_merging()?;
            let head = repo.head_branch()?;
            let branch = branch.unwrap_or(head.clone());
            store::valid_branch(&branch)?;
            let c = client(&repo).await?;
            let r = c.get_ref(&branch).await?.ok_or_else(|| anyhow!("remote has no branch {branch}"))?;
            let l = repo.get_ref(&branch)?;
            if l.as_deref() == Some(r.as_str()) {
                println!("Already up to date.");
                c.close().await;
                return Ok(());
            }
            c.fetch(&repo, &r).await?;
            c.close().await;
            if branch == head {
                // fast-forward, or three-way merge if both sides changed
                let label = format!("remote/{branch}");
                merge::print(&merge::merge_into_head(&repo, &r, &label)?, &label);
            } else {
                if let Some(l) = &l
                    && !repo.is_ancestor(l, &r)? {
                        bail!("{branch} has diverged — run `pvc switch {branch}`, then pull to merge");
                    }
                repo.set_ref(&branch, &r)?;
                println!("Pull {branch} -> {}", &r[..12]);
            }
        }
        Cmd::Push { branch } => {
            let repo = Repo::find()?;
            repo.ensure_not_merging()?;
            let branch = branch.unwrap_or(repo.head_branch()?);
            let l = repo.get_ref(&branch)?.ok_or_else(|| anyhow!("no commits on {branch} yet"))?;
            let c = client(&repo).await?;
            let r = c.get_ref(&branch).await?;
            if r.as_deref() == Some(l.as_str()) {
                println!("Remote is already up to date.");
            } else {
                if let Some(r) = &r
                    && (!repo.has(r) || !repo.is_ancestor(r, &l)?) {
                        bail!("remote has newer commits — run `pvc pull` (merges automatically), then push again");
                    }
                c.push(&repo, &branch, r, &l).await?;
                println!("Push {branch} -> {}", &l[..12]);
            }
            c.close().await;
        }
        Cmd::Commit { message, paths } => {
            let repo = Repo::find()?;
            let r = if paths.is_empty() { repo.commit(&message)? } else { repo.commit_paths(&message, &paths)? };
            match r {
                Some(h) => println!("[{}] {}", &h[..12], message),
                None => println!("Nothing to commit."),
            }
        }
        Cmd::Status => {
            let repo = Repo::find()?;
            let (a, m, d) = repo.status()?;
            println!("branch: {}", repo.head_branch()?);
            if let Some(m) = repo.merge_state()? {
                println!("MERGING {} — conflicts: {}", m.label, m.conflicts.join(", "));
                println!("  when resolved: `pvc commit -m ...`   to cancel: `pvc merge --abort`");
            }
            for p in &a {
                println!("  + {p}");
            }
            for p in &m {
                println!("  ~ {p}");
            }
            for p in &d {
                println!("  - {p}");
            }
            if a.is_empty() && m.is_empty() && d.is_empty() {
                println!("  clean, nothing changed");
            }
        }
        Cmd::Diff { from, to, remote, stat, paths } => {
            use diff::Side;
            let repo = Repo::find()?;
            let head = repo.get_ref(&repo.head_branch()?)?;
            let (old, new) = if remote {
                let branch = from.unwrap_or(repo.head_branch()?);
                let c = client(&repo).await?;
                let r = c.get_ref(&branch).await?.ok_or_else(|| anyhow!("remote has no branch {branch}"))?;
                let l = repo.get_ref(&branch)?;
                c.fetch(&repo, &r).await?; // only downloads objects; branches and files are untouched
                c.close().await;
                println!("local {} → remote {}\n", l.as_deref().map(|h| &h[..12]).unwrap_or("(empty)"), &r[..12]);
                (Side::Commit(repo.tree_of(&l)?), Side::Commit(repo.tree_of(&Some(r))?))
            } else {
                match (from, to) {
                    (None, _) => (Side::Commit(repo.tree_of(&head)?), Side::Work(repo.scan(false)?)),
                    (Some(a), None) => (Side::Commit(repo.tree_of(&Some(repo.resolve(&a)?))?), Side::Work(repo.scan(false)?)),
                    (Some(a), Some(b)) => (
                        Side::Commit(repo.tree_of(&Some(repo.resolve(&a)?))?),
                        Side::Commit(repo.tree_of(&Some(repo.resolve(&b)?))?),
                    ),
                }
            };
            diff::run(&repo, &old, &new, stat, &paths)?;
        }
        Cmd::Log => {
            let repo = Repo::find()?;
            if let Some(h) = repo.get_ref(&repo.head_branch()?)? {
                let mut cs = vec![];
                for c in repo.history(&h, None)? {
                    let cm = repo.read_commit(&c)?;
                    cs.push((c, cm));
                }
                cs.sort_by_key(|c| std::cmp::Reverse(c.1.time));
                for (c, cm) in cs {
                    let t = jiff::Timestamp::from_second(cm.time as i64)
                        .map(|ts| ts.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string())
                        .unwrap_or_default();
                    let mark = if cm.merge.is_some() { " [merge]" } else { "" };
                    println!("{}  {}  {}{}", &c[..12], t, store::clean(&cm.message), mark);
                }
            }
        }
        Cmd::Merge { target, abort } => {
            let repo = Repo::find()?;
            if abort {
                merge::abort(&repo)?;
                println!("Merge aborted; working directory restored.");
            } else {
                let t = target.ok_or_else(|| anyhow!("missing branch name: `pvc merge <branch>`"))?;
                repo.ensure_not_merging()?;
                if !repo.is_clean()? {
                    bail!("you have uncommitted changes — commit before merging");
                }
                let h = repo.resolve(&t)?;
                merge::print(&merge::merge_into_head(&repo, &h, &t)?, &t);
            }
        }
        Cmd::Revert { args, to, message } => {
            let repo = Repo::find()?;
            match to {
                Some(t) => {
                    let target = repo.resolve(&t)?;
                    match merge::revert_to(&repo, &target, &args, message.as_deref())? {
                        Some(h) => println!("[{}] reverted to {} — run `pvc push` to update the remote", &h[..12], &target[..12]),
                        None => println!("Already matches {}.", &target[..12]),
                    }
                }
                None => {
                    let [c] = args.as_slice() else {
                        bail!("give one commit to undo (e.g. `pvc revert HEAD`), or use --to <commit> to go back to a version");
                    };
                    let target = repo.resolve(c)?;
                    match merge::revert_commit(&repo, &target, message.as_deref())? {
                        merge::RevertOutcome::Done(h) => println!("[{}] reverted {} — run `pvc push` to update the remote", &h[..12], &target[..12]),
                        merge::RevertOutcome::Nothing => println!("Nothing to revert: those changes are already undone."),
                        merge::RevertOutcome::Conflicts(cs) => {
                            println!("Reverting {} conflicts with later changes in {} file(s):", &target[..12], cs.len());
                            for c in &cs {
                                println!("  ! {}  — {}", store::clean(&c.path), c.reason);
                            }
                            println!("\nResolve the <<<<<<< sections, then `pvc commit -m \"revert ...\"`, or `pvc merge --abort` to cancel.");
                        }
                    }
                }
            }
        }
        Cmd::Switch { branch } => {
            let repo = Repo::find()?;
            repo.ensure_not_merging()?;
            store::valid_branch(&branch)?;
            if !repo.is_clean()? {
                bail!("you have uncommitted changes");
            }
            let cur = repo.get_ref(&repo.head_branch()?)?;
            match repo.get_ref(&branch)? {
                Some(t) => repo.checkout(&repo.tree_of(&cur)?, &repo.tree_of(&Some(t))?)?,
                None => {
                    if let Some(c) = &cur {
                        repo.set_ref(&branch, c)?;
                    }
                }
            }
            repo.set_head_branch(&branch)?;
            println!("Switched to branch {branch}");
        }
        Cmd::Pushlog { limit } => {
            let repo = Repo::find()?;
            let log = repo.pushlog()?;
            if log.is_empty() {
                println!("No pushes recorded on this machine yet.");
            }
            for r in log.iter().rev().take(limit) {
                let t = jiff::Timestamp::from_second(r.time as i64)
                    .map(|ts| ts.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_default();
                let old = r.old.as_deref().map(|h| &h[..12.min(h.len())]).unwrap_or("(new)");
                let node = &r.node[..10.min(r.node.len())];
                println!(
                    "{t}  {:<20} {:<16} {old} -> {}  {} commit(s)  node {node}",
                    store::clean(&r.key),
                    store::clean(&r.branch),
                    &r.new[..12.min(r.new.len())],
                    r.commits
                );
            }
        }
        Cmd::Key { cmd } => {
            let repo = Repo::find()?;
            match cmd {
                KeyCmd::List => {
                    let id = repo.secret_key()?.public();
                    for t in repo.tokens()? {
                        let name = if t.name.is_empty() { "(unnamed)" } else { t.name.as_str() };
                        println!("{name:<20} {}  {}  {}", t.role, &t.token[..8], net::encode_key(&id, &t.token)?);
                    }
                }
                KeyCmd::Add { name, ro } => {
                    let key = add_key(&repo, ro, name.as_deref())?;
                    eprintln!("New {} key{}:", if ro { "read-only" } else { "read-write" }, name.map(|n| format!(" \"{n}\"")).unwrap_or_default());
                    println!("{key}");
                }
                KeyCmd::Revoke { name_or_prefix: q } => {
                    let mut t = repo.tokens()?;
                    let n = t.len();
                    let by_name = t.iter().any(|x| !x.name.is_empty() && x.name == q);
                    if !by_name && q.len() < 8 {
                        bail!("no key named {q:?}; to revoke by token prefix, give at least 8 characters");
                    }
                    t.retain(|x| if by_name { x.name != q } else { !x.token.starts_with(&q) });
                    repo.save_tokens(&t)?;
                    println!("Revoked {} key(s)", n - t.len());
                }
            }
        }
    }
    Ok(())
}

fn add_key(repo: &Repo, ro: bool, name: Option<&str>) -> Result<String> {
    let token = net::new_token();
    let mut t = repo.tokens()?;
    let name = name.unwrap_or("").to_string();
    if !name.is_empty() {
        store::valid_key_name(&name)?;
        if t.iter().any(|x| x.name == name) {
            bail!("a key named {name:?} already exists");
        }
    }
    t.push(Token { token: token.clone(), role: if ro { "ro".into() } else { "rw".into() }, name });
    repo.save_tokens(&t)?;
    net::encode_key(&repo.secret_key()?.public(), &token)
}

async fn client(repo: &Repo) -> Result<net::Client> {
    let r: Remote = serde_json::from_slice(
        &std::fs::read(repo.dir().join("remote.json")).context("not connected — run `pvc connect --key=...`")?,
    )?;
    net::Client::connect(&net::decode_key(&r.key)?, r.addr, Some(repo.client_key()?)).await
}
