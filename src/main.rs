mod diff;
mod hook;
mod merge;
mod net;
mod pack;
mod stash;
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
    Pull {
        branch: Option<String>,
        /// Fetch the remote's tags instead
        #[arg(long)]
        tags: bool,
    },
    /// Send your commits to the remote
    Push {
        branch: Option<String>,
        /// Send your tags instead
        #[arg(long)]
        tags: bool,
        /// Don't wait for (and show) the server's post-push hook output
        #[arg(long)]
        no_wait: bool,
    },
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
    /// Check the connection to the remote: round-trip time, and whether it goes direct or via a relay
    Ping {
        /// Number of round trips (one per second)
        #[arg(short = 'n', long, default_value_t = 5)]
        count: u32,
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
    /// List, create or delete tags (named versions)
    ///
    ///   pvc tag                 list tags
    ///   pvc tag v1.0            tag the current commit
    ///   pvc tag v1.0 a1b2c3     tag a specific commit
    ///   pvc tag -d v1.0         delete a local tag
    #[command(verbatim_doc_comment)]
    Tag {
        name: Option<String>,
        /// Commit to tag (default: HEAD)
        commit: Option<String>,
        /// Delete the tag (locally)
        #[arg(short, long)]
        delete: bool,
    },
    /// Put uncommitted changes aside, and bring them back later
    ///
    ///   pvc stash [-m msg]      save changes, restore files to the last commit
    ///   pvc stash list
    ///   pvc stash pop [N]       re-apply stash N (default 0) and remove it
    ///   pvc stash apply [N]     re-apply but keep it
    ///   pvc stash drop [N]      delete it
    #[command(verbatim_doc_comment)]
    Stash {
        #[command(subcommand)]
        cmd: Option<StashCmd>,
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
    /// Server-side post-push hook (.pvc/hooks/post-push)
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
    /// Show the post-push hook's recent output (on the server)
    Hooklog {
        /// How many lines to show
        #[arg(short = 'n', long, default_value_t = 60)]
        lines: usize,
        /// Fetch the log from the remote you're connected to (needs a read-write key)
        #[arg(long)]
        remote: bool,
    },
    /// Manage access keys
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    /// Show where the hook lives and whether it will run
    Status,
    /// Run the hook now, as if the current branch had just been pushed
    Run {
        /// Pretend this branch was pushed (default: the current branch)
        #[arg(long)]
        branch: Option<String>,
    },
}

#[derive(Subcommand)]
enum StashCmd {
    /// List stashes, newest first
    List,
    /// Re-apply a stash and remove it (kept if there are conflicts)
    Pop { n: Option<usize> },
    /// Re-apply a stash and keep it
    Apply { n: Option<usize> },
    /// Delete a stash
    Drop { n: Option<usize> },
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
        Cmd::Pull { tags: true, .. } => {
            let repo = Repo::find()?;
            let c = client(&repo).await?;
            let remote = c.list_tags().await?;
            let (mut added, mut same) = (0, 0);
            for (name, h) in &remote {
                match repo.get_tag(name)? {
                    Some(l) if &l == h => same += 1,
                    Some(l) => eprintln!("warning: tag {name} differs (local {} / remote {}), kept local", &l[..12], &h[..12]),
                    None => {
                        c.fetch(&repo, h).await?;
                        repo.set_tag(name, h)?;
                        println!("new tag {name} -> {}", &h[..12]);
                        added += 1;
                    }
                }
            }
            c.close().await;
            println!("{added} new tag(s), {same} already up to date");
        }
        Cmd::Pull { branch, .. } => {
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
        Cmd::Push { tags: true, .. } => {
            let repo = Repo::find()?;
            let local = repo.tags()?;
            if local.is_empty() {
                println!("No local tags. Create one with `pvc tag <name>`.");
                return Ok(());
            }
            let c = client(&repo).await?;
            let remote: std::collections::HashMap<String, String> = c.list_tags().await?.into_iter().collect();
            // objects the server certainly has: the history of its current branch, if we know it
            let mut haves = std::collections::HashSet::new();
            if let Some(r) = c.get_ref(&repo.head_branch()?).await?
                && repo.has(&r)
            {
                haves.extend(repo.history(&r, None)?);
            }
            let mut sent = 0;
            for (name, h) in &local {
                match remote.get(name) {
                    Some(r) if r == h => {}
                    Some(r) => eprintln!("warning: tag {name} already exists on the remote at {} — skipped", &r[..12]),
                    None => {
                        c.push_tag(&repo, name, h, &haves).await?;
                        haves.extend(repo.history(h, None)?);
                        println!("pushed tag {name} -> {}", &h[..12]);
                        sent += 1;
                    }
                }
            }
            c.close().await;
            println!("{sent} tag(s) pushed");
        }
        Cmd::Push { branch, no_wait, .. } => {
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
                if !no_wait {
                    let res = watch_hook(&c, &branch, &l).await;
                    c.close().await;
                    return res;
                }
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
        Cmd::Ping { count } => {
            let repo = Repo::find()?;
            let r: Remote = serde_json::from_slice(
                &std::fs::read(repo.dir().join("remote.json")).context("not connected — run `pvc connect --key=...`")?,
            )?;
            let k = net::decode_key(&r.key)?;
            let how = match r.addr {
                Some(a) => format!("direct address {a}"),
                None => "discovery (no --addr)".into(),
            };
            println!("Connecting to node {} using {how}...", k.id.fmt_short());
            let t = std::time::Instant::now();
            let c = net::Client::connect(&k, r.addr, Some(repo.client_key()?)).await?;
            println!("Connected in {} ms", t.elapsed().as_millis());
            for i in 1..=count.max(1) {
                let d = c.ping().await?;
                println!("#{i}  {:>4} ms   via {}", d.as_millis(), c.path());
                if i < count {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
            println!(
                "{}",
                if c.is_direct() {
                    "Result: direct connection (no relay in the data path)"
                } else {
                    "Result: going through a relay (direct path not established; traffic is still end-to-end encrypted)"
                }
            );
            c.close().await;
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
        Cmd::Tag { name, commit, delete } => {
            let repo = Repo::find()?;
            match (name, delete) {
                (None, _) => {
                    for (n, h) in repo.tags()? {
                        let msg = repo.read_commit(&h).map(|c| c.message).unwrap_or_default();
                        println!("{n:<20} {}  {}", &h[..12], store::clean(&msg));
                    }
                }
                (Some(n), true) => {
                    if !repo.delete_tag(&n)? {
                        bail!("no tag {n}");
                    }
                    println!("Deleted local tag {n} (tags already pushed stay on the remote)");
                }
                (Some(n), false) => {
                    store::valid_branch(&n).map_err(|_| anyhow!("invalid tag name {n:?}: use letters, digits, '-', '_' and '.'"))?;
                    if let Some(h) = repo.get_tag(&n)? {
                        bail!("tag {n} already exists at {}", &h[..12]);
                    }
                    let target = repo.resolve(commit.as_deref().unwrap_or("HEAD"))?;
                    repo.set_tag(&n, &target)?;
                    println!("Tagged {} as {n} — `pvc push --tags` to send it", &target[..12]);
                }
            }
        }
        Cmd::Stash { cmd, message } => {
            let repo = Repo::find()?;
            let report = |cs: &[merge::Conflict], n: usize, kept: bool| {
                if cs.is_empty() {
                    return;
                }
                println!("Applied stash@{{{n}}} with {} conflict(s):", cs.len());
                for c in cs {
                    println!("  ! {}  — {}", store::clean(&c.path), c.reason);
                }
                if kept {
                    println!("Resolve the <<<<<<< sections; the stash was kept (`pvc stash drop {n}` when done).");
                }
            };
            match cmd {
                None => match stash::save(&repo, message.as_deref())? {
                    Some(e) => println!("Saved stash@{{0}}: {}\nFiles are back to the last commit. `pvc stash pop` to restore.", store::clean(&e.message)),
                    None => println!("No local changes to stash."),
                },
                Some(StashCmd::List) => {
                    let l = stash::list(&repo)?;
                    if l.is_empty() {
                        println!("No stashes.");
                    }
                    for (i, e) in l.iter().enumerate() {
                        let t = jiff::Timestamp::from_second(e.time as i64)
                            .map(|ts| ts.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string())
                            .unwrap_or_default();
                        println!("stash@{{{i}}}  {t}  {}", store::clean(&e.message));
                    }
                }
                Some(StashCmd::Pop { n }) => {
                    let n = n.unwrap_or(0);
                    let cs = stash::apply(&repo, n, true)?;
                    if cs.is_empty() {
                        println!("Restored and dropped stash@{{{n}}}.");
                    }
                    report(&cs, n, true);
                }
                Some(StashCmd::Apply { n }) => {
                    let n = n.unwrap_or(0);
                    let cs = stash::apply(&repo, n, false)?;
                    if cs.is_empty() {
                        println!("Applied stash@{{{n}}} (kept).");
                    }
                    report(&cs, n, false);
                }
                Some(StashCmd::Drop { n }) => {
                    let n = n.unwrap_or(0);
                    let e = stash::remove(&repo, n)?;
                    println!("Dropped stash@{{{n}}}: {}", store::clean(&e.message));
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
        Cmd::Hook { cmd } => {
            let repo = Repo::find()?;
            let p = hook::path(&repo);
            match cmd {
                HookCmd::Status => match hook::status(&repo) {
                    hook::Status::Missing => println!("No hook. Create an executable script at {}", p.display()),
                    hook::Status::Unusable(why) => println!("Hook at {} will NOT run: {why}", p.display()),
                    hook::Status::Ready(_) => println!("Hook ready: {} (runs after every accepted push)", p.display()),
                },
                HookCmd::Run { branch } => {
                    let hook = match hook::status(&repo) {
                        hook::Status::Ready(h) => h,
                        hook::Status::Missing => bail!("no hook at {}", p.display()),
                        hook::Status::Unusable(why) => bail!("hook at {} can't run: {why}", p.display()),
                    };
                    let head = repo.head_branch()?;
                    let name = branch.unwrap_or(head.clone());
                    let new = repo.get_ref(&name)?.ok_or_else(|| anyhow!("no commits on {name}"))?;
                    let ev = hook::Event { kind: "push", name: name.clone(), old: None, new, key: "manual".into(), node: "local".into(), checked_out: name == head };
                    println!("Running {} for {name}...", p.display());
                    let o = hook::run(&repo.root, &hook, &ev, hook::TIMEOUT).await?;
                    print!("{}", o.output);
                    match (o.timed_out, o.exit) {
                        (true, _) => bail!("hook timed out"),
                        (false, Some(0)) => println!("Hook finished OK in {:.1}s", o.took.as_secs_f64()),
                        (false, Some(c)) => bail!("hook failed (exit {c})"),
                        (false, None) => bail!("hook was killed by a signal"),
                    }
                }
            }
        }
        Cmd::Hooklog { lines, remote } => {
            let repo = Repo::find()?;
            let t = if remote {
                let c = client(&repo).await?;
                let t = c.hook_log(lines.min(5000) as u32).await;
                c.close().await;
                t?
            } else {
                hook::tail(&repo, lines)
            };
            if t.is_empty() {
                println!("The hook hasn't run yet.");
            } else {
                // hook output may contain terminal escapes: sanitize line by line
                for l in t.lines() {
                    println!("{}", store::clean(l));
                }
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

/// After a push, stream the server's post-push hook output until it finishes.
/// Ctrl+C only stops watching: the hook keeps running on the server.
async fn watch_hook(c: &net::Client, branch: &str, commit: &str) -> Result<()> {
    use std::io::Write;
    let mut offset = 0u64;
    let (mut started, mut said_queued) = (false, false);
    loop {
        let v = match c.hook_status(branch, commit, offset).await {
            Ok(v) => v,
            Err(e) => {
                // an older server without this request, or a network hiccup: the push itself succeeded
                if !e.to_string().contains("malformed request") {
                    eprintln!("(could not follow the server hook: {e})");
                }
                return Ok(());
            }
        };
        match v.state.as_str() {
            "none" => return Ok(()),
            "skipped" => {
                eprintln!("server hook did not run: {}", store::clean(&v.note));
                return Ok(());
            }
            "queued" if !said_queued => {
                println!("(server hook queued behind another deploy...)");
                said_queued = true;
            }
            _ => {}
        }
        if !started && (v.state == "running" || v.state == "done") {
            println!("── server hook output (Ctrl+C stops watching; the hook keeps running) ──");
            started = true;
        }
        if !v.data.is_empty() {
            // remote output: keep newlines and tabs, neutralize other control characters
            let text: String = String::from_utf8_lossy(&v.data)
                .chars()
                .map(|ch| match ch {
                    '\n' | '\t' => ch,
                    '\r' => '\n',
                    c if c.is_control() => '?',
                    c => c,
                })
                .collect();
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
        offset = v.offset;
        if v.state == "done" {
            let secs = v.took_ms as f64 / 1000.0;
            return match (v.timed_out, v.exit) {
                (true, _) => bail!("pushed, but the server hook was killed after {secs:.0}s (timeout)"),
                (false, Some(0)) => {
                    println!("── server hook ok ({secs:.1}s) ──");
                    Ok(())
                }
                (false, Some(code)) => bail!("pushed, but the server hook FAILED (exit {code}) — see the output above"),
                (false, None) => bail!("pushed, but the server hook was killed by a signal"),
            };
        }
        if v.data.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    }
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
