//! Server-side `post-push` hook: `.pvc/hooks/post-push` runs after every accepted push.
//!
//! The hook lives inside `.pvc/`, which pvc never tracks or transfers, and pushed trees can't
//! contain `.pvc` paths. So only someone with shell access on the server can create or change
//! it — a push can't plant a hook. Runs are serialized, time-limited, and logged to
//! `.pvc/hook.log`.
use crate::store::Repo;
use anyhow::{Result, anyhow};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A hook that runs longer than this is killed
pub const TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Keep at most this much hook output per run in the log
const MAX_OUTPUT: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct Event {
    /// "push" or "tag"
    pub kind: &'static str,
    /// branch or tag name
    pub name: String,
    pub old: Option<String>,
    pub new: String,
    pub key: String,
    pub node: String,
    /// true if the pushed branch is the one checked out here (files were updated)
    pub checked_out: bool,
}

pub fn path(repo: &Repo) -> PathBuf {
    repo.dir().join("hooks").join("post-push")
}

pub enum Status {
    Missing,
    /// exists but can't be run (not executable, or writable by other users)
    Unusable(String),
    Ready(PathBuf),
}

pub fn status(repo: &Repo) -> Status {
    let p = path(repo);
    let Ok(m) = std::fs::metadata(&p) else { return Status::Missing };
    if !m.is_file() {
        return Status::Unusable("not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = m.permissions().mode();
        if mode & 0o111 == 0 {
            return Status::Unusable(format!("not executable — run: chmod +x {}", p.display()));
        }
        if mode & 0o002 != 0 {
            return Status::Unusable(format!("writable by any user — refusing to run it (chmod o-w {})", p.display()));
        }
    }
    Status::Ready(p)
}

pub struct Outcome {
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    pub took: Duration,
}

/// Live state of a hook run, kept in memory so clients can follow its output
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunState {
    Queued,
    Running,
    Done,
    Skipped,
}

pub struct RunInfo {
    kind: &'static str,
    name: String,
    new: String,
    state: RunState,
    out_path: Option<PathBuf>,
    /// output bytes once finished, and the file offset where they start (older bytes trimmed)
    output: Vec<u8>,
    output_start: u64,
    exit: Option<i32>,
    timed_out: bool,
    took: Duration,
    note: String,
}

pub type RunHandle = std::sync::Arc<std::sync::Mutex<RunInfo>>;

/// The most recent runs (newest last)
static RUNS: std::sync::Mutex<std::collections::VecDeque<RunHandle>> = std::sync::Mutex::new(std::collections::VecDeque::new());
const KEEP_RUNS: usize = 20;
/// Max output bytes returned per status request
const CHUNK: usize = 64 * 1024;

fn register(ev: &Event, state: RunState, note: String) -> RunHandle {
    let h = std::sync::Arc::new(std::sync::Mutex::new(RunInfo {
        kind: ev.kind,
        name: ev.name.clone(),
        new: ev.new.clone(),
        state,
        out_path: None,
        output: Vec::new(),
        output_start: 0,
        exit: None,
        timed_out: false,
        took: Duration::ZERO,
        note,
    }));
    let mut runs = RUNS.lock().unwrap();
    runs.push_back(h.clone());
    while runs.len() > KEEP_RUNS {
        runs.pop_front();
    }
    h
}

/// What a client sees when following the hook run for one push
pub struct View {
    /// "none", "queued", "running", "done" or "skipped"
    pub state: &'static str,
    pub data: Vec<u8>,
    pub offset: u64,
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub took: Duration,
    pub note: String,
}

/// Output of the latest hook run for a push of `commit` to `branch`, from byte `offset` on
pub fn view(repo: &Repo, branch: &str, commit: &str, offset: u64) -> View {
    let mut v = View { state: "none", data: Vec::new(), offset, exit: None, timed_out: false, took: Duration::ZERO, note: String::new() };
    let found = RUNS.lock().unwrap().iter().rev().find(|r| {
        let r = r.lock().unwrap();
        r.kind == "push" && r.name == branch && r.new == commit
    }).cloned();
    let Some(run) = found else {
        v.note = match status(repo) {
            Status::Missing => "no hook on the server".into(),
            Status::Unusable(w) => w,
            Status::Ready(_) => "no hook run found for this push".into(),
        };
        return v;
    };
    let r = run.lock().unwrap();
    v.note = r.note.clone();
    match r.state {
        RunState::Queued => v.state = "queued",
        RunState::Skipped => v.state = "skipped",
        RunState::Running => {
            v.state = "running";
            if let Some(p) = &r.out_path
                && let Ok(mut f) = std::fs::File::open(p)
            {
                use std::io::{Seek, SeekFrom};
                if f.seek(SeekFrom::Start(offset)).is_ok() {
                    let _ = f.take(CHUNK as u64).read_to_end(&mut v.data);
                }
            }
            v.offset = offset + v.data.len() as u64;
        }
        RunState::Done => {
            let idx = (offset.saturating_sub(r.output_start) as usize).min(r.output.len());
            let end = (idx + CHUNK).min(r.output.len());
            v.data = r.output[idx..end].to_vec();
            v.offset = r.output_start + end as u64;
            // report "done" only once all output has been delivered
            v.state = if end == r.output.len() { "done" } else { "running" };
            v.exit = r.exit;
            v.timed_out = r.timed_out;
            v.took = r.took;
        }
    }
    v
}

/// Run the hook now (serialized with other runs) and return its combined stdout+stderr.
///
/// Output goes to a temporary file rather than a pipe: a hook that starts a background
/// process (`nohup app &`) would otherwise keep the pipe open and hang every later deploy.
/// The hook gets its own process group, which is killed as a whole on timeout.
pub async fn run(repo_root: &Path, hook: &Path, ev: &Event, timeout: Duration) -> Result<Outcome> {
    run_tracked(repo_root, hook, ev, timeout, None).await
}

async fn run_tracked(repo_root: &Path, hook: &Path, ev: &Event, timeout: Duration, live: Option<&RunHandle>) -> Result<Outcome> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let _g = LOCK.lock().await;
    let start = Instant::now();
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out_path = repo_root.join(crate::store::DIR).join(format!("hook-output-{}-{seq}.tmp", std::process::id()));
    let out_file = std::fs::File::create(&out_path)?;
    let mut cmd = tokio::process::Command::new(hook);
    cmd.current_dir(repo_root)
        .env("PVC_EVENT", ev.kind)
        .env("PVC_BRANCH", if ev.kind == "push" { ev.name.as_str() } else { "" })
        .env("PVC_TAG", if ev.kind == "tag" { ev.name.as_str() } else { "" })
        .env("PVC_OLD", ev.old.as_deref().unwrap_or(""))
        .env("PVC_NEW", &ev.new)
        .env("PVC_KEY_NAME", &ev.key)
        .env("PVC_NODE", &ev.node)
        .env("PVC_CHECKED_OUT", if ev.checked_out { "1" } else { "0" })
        .env("PVC_REPO", repo_root)
        .stdin(std::process::Stdio::null())
        .stdout(out_file.try_clone()?)
        .stderr(out_file)
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let spawned = cmd.spawn();
    drop(cmd);
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            return Err(anyhow!("could not start hook: {e}"));
        }
    };
    if let Some(h) = live {
        let mut r = h.lock().unwrap();
        r.state = RunState::Running;
        r.out_path = Some(out_path.clone());
    }
    let (exit, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(st) => (st?.code(), false),
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: plain kill(2) on the hook's own process group
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let _ = child.kill().await;
            (None, true)
        }
    };
    let (bytes, start_at) = read_tail(&out_path, MAX_OUTPUT);
    let took = start.elapsed();
    if let Some(h) = live {
        let mut r = h.lock().unwrap();
        r.output = bytes.clone();
        r.output_start = start_at;
        r.exit = exit;
        r.timed_out = timed_out;
        r.took = took;
        r.out_path = None;
        r.state = RunState::Done;
    }
    // a background process may still hold the file open: it keeps writing to the unlinked file
    let _ = std::fs::remove_file(&out_path);
    Ok(Outcome { exit, timed_out, output: String::from_utf8_lossy(&bytes).into_owned(), took })
}

/// Last `max` bytes of a file, and the offset they start at
fn read_tail(p: &Path, max: usize) -> (Vec<u8>, u64) {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(p) else { return (Vec::new(), 0) };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max as u64);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.take(max as u64).read_to_end(&mut buf);
    (buf, start)
}

fn header(ev: &Event) -> String {
    let t = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M:%S").to_string();
    let old = ev.old.as_deref().map(|h| &h[..12.min(h.len())]).unwrap_or("(new)");
    format!("=== {t}  {} {}  {old} -> {}  by {} (node {})", ev.kind, ev.name, &ev.new[..12.min(ev.new.len())], ev.key, &ev.node[..10.min(ev.node.len())])
}

fn footer(o: &Outcome) -> String {
    let secs = o.took.as_secs_f64();
    match (o.timed_out, o.exit) {
        (true, _) => format!("=== KILLED after {secs:.1}s (timeout)"),
        (false, Some(0)) => format!("=== ok (exit 0) after {secs:.1}s"),
        (false, Some(c)) => format!("=== FAILED (exit {c}) after {secs:.1}s"),
        (false, None) => format!("=== FAILED (killed by a signal) after {secs:.1}s"),
    }
}

fn append_log(repo: &Repo, text: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(repo.dir().join("hook.log")) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Run the hook for `ev`, then record the result in `.pvc/hook.log` and the server output
pub async fn run_and_log(repo_root: PathBuf, ev: Event, live: Option<RunHandle>) {
    let repo = Repo { root: repo_root.clone() };
    let hook = match status(&repo) {
        Status::Missing => return,
        Status::Unusable(why) => {
            let msg = format!("{}\n=== hook NOT run: {why}\n", header(&ev));
            eprintln!("post-push hook not run: {why}");
            append_log(&repo, &msg);
            return;
        }
        Status::Ready(p) => p,
    };
    println!("running post-push hook for {} {}", ev.kind, ev.name);
    let text = match run_tracked(&repo_root, &hook, &ev, TIMEOUT, live.as_ref()).await {
        Ok(o) => {
            let f = footer(&o);
            println!("post-push hook: {}", f.trim_start_matches("=== "));
            let mut out = o.output;
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            format!("{}\n{out}{f}\n", header(&ev))
        }
        Err(e) => {
            eprintln!("post-push hook error: {e}");
            if let Some(h) = &live {
                let mut r = h.lock().unwrap();
                r.state = RunState::Skipped;
                r.note = e.to_string();
            }
            format!("{}\n=== ERROR: {e}\n", header(&ev))
        }
    };
    append_log(&repo, &text);
}

/// Start the hook in the background; the push response doesn't wait for it
pub fn spawn(repo_root: PathBuf, ev: Event) {
    // registered before the push is acknowledged, so a client polling right away finds it
    let live = match status(&Repo { root: repo_root.clone() }) {
        Status::Missing => return,
        Status::Unusable(why) => register(&ev, RunState::Skipped, why),
        Status::Ready(_) => register(&ev, RunState::Queued, String::new()),
    };
    tokio::spawn(run_and_log(repo_root, ev, Some(live)));
}

/// Last `lines` lines of `.pvc/hook.log`
pub fn tail(repo: &Repo, lines: usize) -> String {
    let s = std::fs::read_to_string(repo.dir().join("hook.log")).unwrap_or_default();
    let all: Vec<&str> = s.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn setup(name: &str, script: &str, mode: u32) -> (PathBuf, Repo) {
        let d = std::env::temp_dir().join(format!("pvchook-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let r = Repo::init(&d).unwrap();
        std::fs::create_dir_all(r.dir().join("hooks")).unwrap();
        let p = path(&r);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        (d, r)
    }
    fn ev() -> Event {
        Event { kind: "push", name: "main".into(), old: None, new: "ab".repeat(32), key: "laptop-hanh".into(), node: "n".repeat(52), checked_out: true }
    }

    #[tokio::test]
    async fn runs_with_env_cwd_and_merged_output() {
        let (d, r) = setup("env", "#!/bin/sh\necho out1\necho err1 >&2\necho \"$PVC_EVENT $PVC_BRANCH $PVC_KEY_NAME $PVC_CHECKED_OUT $(pwd)\"\nexit 0\n", 0o755);
        let Status::Ready(h) = status(&r) else { panic!() };
        let o = run(&d, &h, &ev(), TIMEOUT).await.unwrap();
        assert_eq!(o.exit, Some(0));
        assert!(o.output.contains("out1") && o.output.contains("err1"));
        let canon = d.canonicalize().unwrap();
        assert!(o.output.contains(&format!("push main laptop-hanh 1 {}", canon.display())), "{}", o.output);
        run_and_log(d.clone(), ev(), None).await;
        let log = tail(&r, 20);
        assert!(log.contains("by laptop-hanh") && log.contains("=== ok (exit 0)"), "{log}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn failure_and_timeout_are_reported() {
        let (d, r) = setup("fail", "#!/bin/sh\necho building\nexit 3\n", 0o755);
        let Status::Ready(h) = status(&r) else { panic!() };
        let o = run(&d, &h, &ev(), TIMEOUT).await.unwrap();
        assert_eq!((o.exit, o.timed_out), (Some(3), false));
        std::fs::write(&h, "#!/bin/sh\nsleep 30\n").unwrap();
        let t = Instant::now();
        let o = run(&d, &h, &ev(), Duration::from_millis(500)).await.unwrap();
        assert!(o.timed_out && t.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn background_process_started_by_hook_does_not_hang_it() {
        // a typical "restart the app" mistake: start a long-running process in the background
        let (d, r) = setup("bg", "#!/bin/sh\necho restarting\nsleep 30 &\necho done\n", 0o755);
        let Status::Ready(h) = status(&r) else { panic!() };
        let t = Instant::now();
        let o = run(&d, &h, &ev(), TIMEOUT).await.unwrap();
        assert_eq!(o.exit, Some(0));
        assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
        assert!(o.output.contains("restarting") && o.output.contains("done"));
        // no temp output files left behind
        assert!(std::fs::read_dir(r.dir()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with("hook-output")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_unsafe_or_non_executable_hooks() {
        let (d, r) = setup("perm", "#!/bin/sh\n", 0o644);
        assert!(matches!(status(&r), Status::Unusable(ref w) if w.contains("not executable")));
        std::fs::set_permissions(path(&r), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(status(&r), Status::Unusable(ref w) if w.contains("writable by any user")));
        std::fs::set_permissions(path(&r), std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(matches!(status(&r), Status::Ready(_)));
        std::fs::remove_file(path(&r)).unwrap();
        assert!(matches!(status(&r), Status::Missing));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
