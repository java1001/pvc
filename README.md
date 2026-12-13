# pvc — peer version control

A tiny, self-hosted version control tool. One binary, one key, no Git, no SSH, no VPN.

```bash
# on your server
pvc init          # prints a KEY
pvc serve

# on your laptop
pvc connect --key=<KEY>
pvc pull
pvc commit -m "fix login"
pvc push
```

> **Status: experimental.** pvc is a young project that has not been independently audited. Keep a backup of anything important. See [SECURITY.md](SECURITY.md).

[Tiếng Việt](README.vi.md)

## Why

Sometimes you just want to move code between your own machines (a laptop and a VPS, two desktops, a build box) without setting up a Git server, managing SSH keys, or joining a VPN. pvc gives you:

- **One key to connect.** A key identifies the server *and* authorizes you. Share it, and the other machine can pull/push. Revoke it, and access stops immediately.
- **Works across networks.** Connections use QUIC over [iroh](https://iroh.computer): end-to-end encrypted, with automatic NAT hole punching and an encrypted relay fallback. No port forwarding needed. With a public server you can also connect directly by IP.
- **Familiar workflow.** `commit`, `pull`, `push`, `diff`, `log`, branches, and three-way merge with conflict markers.

## Install

**Prebuilt binary** (macOS Apple Silicon / Intel, Linux x86_64 / ARM64), no Rust needed. Pick your platform:

```bash
# macOS, Apple Silicon (M1–M4)
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-aarch64-apple-darwin.tar.gz | tar xz pvc
# macOS, Intel
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-apple-darwin.tar.gz | tar xz pvc
# Linux x86_64
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-unknown-linux-gnu.tar.gz | tar xz pvc
# Linux ARM64
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-aarch64-unknown-linux-gnu.tar.gz | tar xz pvc

sudo install -m 755 pvc /usr/local/bin/pvc && rm pvc
pvc --version
```

Each release also lists a `SHA256SUMS` file to verify downloads. The macOS binaries aren't signed: if you download them with a browser instead of `curl`, macOS may block them. Run `xattr -d com.apple.quarantine pvc` once to allow it.

**From source** (Rust 1.91+ and a C compiler for zstd):

```bash
# macOS: xcode-select --install     Ubuntu/Debian: sudo apt install -y build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh    # if you don't have Rust
cargo install --git https://github.com/java1001/pvc
```

## Quick start

Pick the case that matches where your code is today. In both, the server runs `pvc serve` and your laptop connects with the key.

### A. The code is on the server

**Server**

```bash
cd /srv/myapp
pvc init                     # prints a read-write KEY — keep it secret
pvc commit -m "initial"
pvc serve --port 7777        # open UDP 7777 in your firewall (see below)
```

**Laptop**

```bash
mkdir myapp && cd myapp
PVC_KEY=<KEY> pvc connect --addr <SERVER_IP>:7777
pvc pull
# ...edit code...
pvc commit -m "add feature"
pvc push
```

### B. The code is on your laptop, the server folder is empty (or only has server-only files like `.env`)

**Server** — init only, don't commit:

```bash
mkdir -p /srv/myapp && cd /srv/myapp
pvc init                     # prints the KEY
pvc serve --port 7777
```

**Laptop** — inside your existing project:

```bash
cd ~/code/myapp
PVC_KEY=<KEY> pvc connect --addr <SERVER_IP>:7777    # "Remote has no commits yet."
pvc status                   # check what will be uploaded — see "Ignoring files" first
pvc commit -m "initial import"
pvc push                     # the files appear in /srv/myapp on the server
```

`--addr` is optional. Without it, pvc finds the server through iroh's public discovery and relay service, which also works when both machines are behind NAT. Run `pvc ping` to see whether the connection is direct (NAT hole punching worked) or going through a relay; see [Testing the connection](#testing-the-connection-nat-traversal). `PVC_KEY=...` keeps the key out of your shell history (`--key=<KEY>` works too).

**The other direction:** any machine can serve. Run `pvc key add` and `pvc serve` on the laptop, then `pvc connect` from the server.

## Ignoring files

pvc reads `.gitignore` and `.pvcignore` (same syntax as `.gitignore`) in every directory. `.git/` and `.pvc/` are never tracked. Use `.pvcignore` for things you want out of pvc but not necessarily out of Git:

```gitignore
# .pvcignore
node_modules/
vendor/
target/
dist/
*.log
.env
.env.*
!.env.example
```

- Create it **before your first commit** and check `pvc status`.
- `.pvcignore` is itself committed and synced, so both machines use the same rules.
- Ignored files on the server (for example a server-only `.env`) are never overwritten or deleted by pvc: if a push would replace one with different content, the push is refused.
- ⚠️ **Ignoring a file that was already committed removes it from the next commit, and the next push deletes it on the receiving machine.** If that file must stay on the server (like `.env`), copy it somewhere safe before you push, or put it back afterwards.

## Running on a Linux server (Ubuntu/Debian)

**1. Install** the prebuilt binary (or build from source, see [Install](#install)):

```bash
curl -fsSL https://github.com/java1001/pvc/releases/latest/download/pvc-x86_64-unknown-linux-gnu.tar.gz | tar xz pvc
sudo install -m 755 pvc /usr/local/bin/pvc && rm pvc
```

**2. Open the port.** pvc uses QUIC, which runs over **UDP**:

```bash
sudo ufw allow 7777/udp
```

If your provider has its own firewall (AWS security groups, DigitalOcean/Vultr/Hetzner cloud firewalls), allow **UDP 7777** there too.

**3. Run it as a service** so it survives reboots. Save this as `/etc/systemd/system/pvc-myapp.service`, replacing `deploy` with your user and `/srv/myapp` with your path:

```ini
[Unit]
Description=pvc serve for myapp
After=network-online.target
Wants=network-online.target

[Service]
User=deploy
WorkingDirectory=/srv/myapp
ExecStart=/usr/local/bin/pvc serve --port 7777
Restart=always
# hardening: pvc can only write inside the project directory
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/srv/myapp
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

Then:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now pvc-myapp
sudo systemctl status pvc-myapp      # should show "Waiting for connections..."
journalctl -u pvc-myapp -f           # see pushes as they arrive
```

- **Several projects:** one service per project, each with its own directory and port (7777, 7778, ...).
- **Lost the key?** Run `pvc key list` in the project directory on the server.
- **"would overwrite or delete local changes in: ..."**: a push would replace files that were edited directly on the server, so pvc refuses and keeps them. On the server run `pvc commit -m "server edits"`, then run `pvc pull` (merges) and `pvc push` from your laptop. Untracked files that a push doesn't touch never block it.
- pvc only writes files. If your app needs a build or restart after a push, run that separately.

## Deploy on push (post-push hook)

Make the server build and restart your app after every push. On the server, create `.pvc/hooks/post-push` in the project directory. It can be any executable, and it runs in the background after each accepted push, so `pvc push` doesn't wait for the build.

```bash
# on the server, as the user that runs pvc (e.g. sudo -u pvc -s)
cd /srv/myapp
mkdir -p .pvc/hooks
cat > .pvc/hooks/post-push <<'EOF'
#!/bin/bash
set -e
# deploy only when main changes
[ "$PVC_BRANCH" = "main" ] || exit 0
exec /opt/deploy/myapp.sh
EOF
chmod +x .pvc/hooks/post-push
pvc hook status          # "Hook ready"
pvc hook run             # try it now, without pushing
```

An example `/opt/deploy/myapp.sh` for a Python app (adapt the build steps to your stack):

```bash
#!/bin/bash
set -e
cd /srv/myapp
./venv/bin/pip install -q -r requirements.txt
sudo systemctl restart myapp
echo "deployed $PVC_NEW"
```

**Environment variables** passed to the hook:

| Variable | Value |
|---|---|
| `PVC_EVENT` | `push` (branch) or `tag` |
| `PVC_BRANCH` / `PVC_TAG` | the branch or tag that was pushed (the other one is empty) |
| `PVC_OLD` / `PVC_NEW` | commit before / after (`PVC_OLD` empty for a new branch or tag) |
| `PVC_CHECKED_OUT` | `1` if the files in the directory were updated (the pushed branch is checked out) |
| `PVC_KEY_NAME`, `PVC_NODE` | who pushed |
| `PVC_REPO` | the project directory (also the working directory) |

**See the output on your laptop:** `pvc push` waits for the hook and prints its output live, then the result. If the hook fails, `pvc push` exits with an error.

```
$ pvc push
Push main -> 7eee756d36e3
── server hook output (Ctrl+C stops watching; the hook keeps running) ──
==> building 7eee756d36e3 pushed by laptop-hanh
==> restarting app
==> deployed OK
── server hook ok (2.5s) ──
```

`Ctrl+C` only stops watching, and the deploy continues on the server. Use `pvc push --no-wait` to skip waiting. Hook output is only shown to read-write keys.

**Logs:** every run's output and result (`ok`, `FAILED (exit N)`, or `KILLED` after the 1-hour timeout) is kept in `.pvc/hook.log`. View it with `pvc hooklog` on the server, or `pvc hooklog --remote` from your laptop. Runs also appear in `journalctl -u pvc-myapp`. Runs are queued, never parallel.

**Notes:**

- **Keep deploy scripts outside the repo** (e.g. `/opt/deploy/`). A script inside the repo can be changed by anyone with a read-write key just by pushing. `.pvc/hooks/` itself can never be pushed. But builds still run pushed code (`pip install`, `npm install`, `make`…), so **a read-write key is effectively deploy access**. Give read-only keys to anyone who only needs to pull.
- **Restart the app through its own systemd service** (`systemctl restart myapp`), not with `nohup app &`. A process started from the hook belongs to the pvc service and is stopped whenever pvc restarts.
- **Using `sudo` in the hook:** allow only the exact command, and remove `NoNewPrivileges=true` from the pvc service (it blocks sudo):
  ```bash
  sudo visudo -f /etc/sudoers.d/pvc-deploy
  # add the line:  pvc ALL=(root) NOPASSWD: /usr/bin/systemctl restart myapp
  ```
- With `ProtectSystem=strict`, the hook can only write to the paths in `ReadWritePaths=`. If your build writes elsewhere (e.g. `~/.cache`, `~/.npm`), add those paths.

## Testing the connection (NAT traversal)

You only need one laptop and one Linux VPS to check that pvc connects in each situation. `pvc ping` shows whether the connection is **direct** (UDP straight between the machines, after NAT hole punching) or going through a **relay** (fallback; still end-to-end encrypted, just slower).

### Test 1: laptop behind NAT, server with a public IP

Run `pvc serve` on the VPS as usual (see [Quick start](#quick-start)). On the laptop, connect **without** `--addr`, so pvc has to find the server through discovery:

```bash
mkdir /tmp/nat1 && cd /tmp/nat1
PVC_KEY=<KEY> pvc connect
pvc ping -n 10
pvc pull
```

### Test 2: both machines behind NAT

Run the server inside a Docker container on the VPS, without publishing any port (no `-p`). The container sits behind Docker's NAT and can't accept incoming connections. This is the hard case.

On the VPS (Ubuntu; skip the first line if Docker is installed):

```bash
apt update && apt install -y docker.io && systemctl enable --now docker
docker run -d --name pvc-nat -v /usr/local/bin/pvc:/usr/local/bin/pvc:ro ubuntu:24.04 sleep infinity
docker exec pvc-nat bash -c 'apt-get update -qq && apt-get install -y -qq ca-certificates >/dev/null'
docker exec pvc-nat bash -c 'mkdir -p /repo && cd /repo && echo hello > a.txt && pvc init && pvc commit -m init'
docker exec -w /repo pvc-nat pvc key list
docker exec -d -w /repo pvc-nat pvc serve
```

Copy the key printed by `pvc key list`, then on the laptop:

```bash
mkdir /tmp/nat2 && cd /tmp/nat2
PVC_KEY=<KEY_FROM_DOCKER> pvc connect
pvc ping -n 10
pvc pull && cat a.txt
echo test > b.txt && pvc commit -m b && pvc push
```

`cat a.txt` should print `hello`. To check the push arrived, run `docker exec pvc-nat cat /repo/b.txt` on the VPS: it should print `test`.

### Test 3: hard NAT (mobile network)

Connect the laptop to a phone's 4G/5G hotspot and repeat `pvc ping -n 10` in `/tmp/nat2`. Mobile carriers often use carrier-grade NAT, where hole punching can fail. This is how you check that the relay fallback works.

### Reading the result

A real run of Test 2 (laptop in Vietnam, server in San Francisco):

```
Connecting to node c7ff1f9c27 using discovery (no --addr)...
Connected in 2158 ms
#1   290 ms   via relay https://usw1-1.relay.n0.iroh.link./ (rtt 770 ms)
#2   184 ms   via direct 203.0.113.10:53681 (rtt 212 ms)
#3   184 ms   via direct 203.0.113.10:53681 (rtt 209 ms)
...
Result: direct connection (no relay in the data path)
```

- **`direct`**: hole punching worked. Connections usually start on a relay and switch to direct within a second or two, so use `-n 10`.
- **`relay` on every line**: no direct path, but the relay fallback works. Everything still works, with higher latency.
- **`could not reach the remote`**: a real failure. Check the server's output (`docker logs pvc-nat` for Test 2). `warning: relay/discovery unreachable` there means the server couldn't register with discovery, so connect with `--addr` or check its outbound network access.

Clean up afterwards with `docker rm -f pvc-nat`, plus `apt remove -y docker.io` if you installed Docker only for this.

## Commands

| Command | Description |
|---|---|
| `pvc init` | Create a repo in the current directory and print a read-write key |
| `pvc serve [--port N]` | Accept pull/push from machines that have a key |
| `pvc connect --key=K [--addr ip:port]` | Connect this directory to a remote (creates the repo if needed) |
| `pvc pull [branch]` | Fetch and update; merges automatically if both sides changed |
| `pvc push [branch]` | Send your commits (fast-forward only — pull first if the remote moved) |
| `pvc commit -m MSG` | Snapshot the whole working directory |
| `pvc commit -m MSG a.py src/` | Commit only these files/directories; other changes stay uncommitted |
| `pvc ping [-n N]` | Check the connection: round-trip time, and whether it's direct or via a relay |
| `pvc status` | Show added (`+`), modified (`~`) and deleted (`-`) files |
| `pvc log` | Show history with dates; merge commits are marked `[merge]` |
| `pvc diff` | Working directory vs the last commit |
| `pvc diff A` | Commit `A` vs the working directory |
| `pvc diff A B` | Commit vs commit. `A`/`B` can be a branch, a hash prefix (4+ chars), or `HEAD~N` |
| `pvc diff --remote` | Your branch vs the remote's, without changing anything locally |
| `pvc diff ... --stat` / `-- path/` | Summary only / limit to files or folders |
| `pvc switch <branch>` | Switch to a branch, creating it if needed |
| `pvc tag [name [commit]]` / `pvc tag -d name` | List / create / delete tags |
| `pvc push --tags` / `pvc pull --tags` | Send / fetch tags |
| `pvc stash [-m msg]` | Put uncommitted changes aside |
| `pvc stash list` / `pop [N]` / `apply [N]` / `drop [N]` | Manage stashes |
| `pvc merge <branch>` | Merge another branch into the current one |
| `pvc merge --abort` | Cancel an in-progress merge (or revert) |
| `pvc revert <commit>` | Undo one commit, as a new commit |
| `pvc revert --to <commit> [paths]` | Make all files (or only `paths`) match an earlier version, as a new commit |
| `pvc key add [--name N] [--ro]` | Create a new key, optionally named (`--ro` = pull only) |
| `pvc key list` | List keys with their names |
| `pvc key revoke <name>` | Revoke a key by name, or by the first 8+ characters of its token (takes effect immediately) |
| `pvc pushlog [-n N]` | On the server: who pushed what, newest first |
| `pvc hook status` / `pvc hook run` | On the server: check / test-run the post-push hook |
| `pvc hooklog [-n N] [--remote]` | Output of recent hook runs (`--remote`: from the server you're connected to) |
| `pvc push --no-wait` | Push without waiting for the server's hook output |

Files matched by `.gitignore` or `.pvcignore` are not tracked — see [Ignoring files](#ignoring-files).

## Keys and push log

Give each person or machine its own named key, so you can see who pushed what and revoke one without affecting the others. On the server:

```bash
pvc key add --name laptop-hanh          # read-write
pvc key add --name ci-server --ro       # pull only
pvc key list                            # name, role, token prefix, key
pvc key revoke laptop-hanh              # takes effect immediately
```

The key created by `pvc init` is named `owner`. Every pull and push shows up in the server's output (`journalctl -u pvc-myapp -f` when it runs as a service):

```
push by laptop-hanh (node f5837c9ae9): main fe44dbb9b12d -> 0c670a331310 (1 commit(s))
```

Accepted pushes are also recorded in `.pvc/pushlog` on the server:

```bash
pvc pushlog            # last 20 pushes, newest first
pvc pushlog -n 100
```

```
2026-12-12 20:18:57  laptop-hanh    main   2f5f653bf2d1 -> a4a89ef22f2b  1 commit(s)  node f5837c9ae9
2026-12-12 20:18:57  macbook-minh   main   0c670a331310 -> 2f5f653bf2d1  2 commit(s)  node 074a2b5b03
```

Each local clone has a stable node ID (`.pvc/client.key`), so if several machines share one key you can still tell them apart. The log records which **key** pushed: if a key leaks, the log shows the key's name, not the real person behind it.

## Branches

Work on a feature without touching the code running on the server:

```bash
pvc switch feature-login        # create a branch from the current commit and switch to it
# ...edit code...
pvc commit -m "add login"
pvc push feature-login          # send the branch to the server
```

The server's working directory stays on `main`: pushing another branch only stores it, so the running app doesn't change.

On another machine:

```bash
pvc pull feature-login
pvc switch feature-login
```

When the feature is done, merge it into `main` and deploy:

```bash
pvc switch main
pvc merge feature-login
pvc push                        # now the files on the server change
```

- `pvc switch` needs a clean working directory: commit first.
- Branch names may contain letters, digits, `-`, `_` and `.` (no `/`): use `feature-login`, not `feature/login`.
- `pvc status` shows the current branch on its first line.

## Merging

When both machines changed the same branch, `pvc pull` does a three-way merge:

- **Different parts changed:** merged automatically into a merge commit. Then `pvc push`.
- **Same lines changed:** the file gets conflict markers:
  ```
  <<<<<<< local
  your version
  =======
  their version
  >>>>>>> remote/main
  ```
  Edit the file, then `pvc commit -m "merge"` and `pvc push`. Or run `pvc merge --abort` to go back.
- **Deleted on one side, edited on the other:** the edited version is kept and reported as a conflict.
- **Binary file changed on both sides:** your version is kept and reported as a conflict.

While a merge is in progress, `push`, `pull` and `switch` are blocked, and `commit` refuses files that still contain conflict markers.

## Tags

Name a version so you can find it, compare against it, or roll back to it later:

```bash
pvc tag v1.0                     # tag the current commit
pvc tag v0.9 a1b2c3              # tag an earlier commit
pvc tag                          # list tags
pvc push --tags                  # send your tags to the server
pvc pull --tags                  # get the server's tags
pvc diff v1.0 HEAD --stat        # tags work wherever a commit is expected
pvc revert --to v1.0 && pvc push # roll the server back to v1.0
```

Tags are immutable on the server: pushing a tag that already exists there at a different commit is refused. `pvc tag -d <name>` deletes a tag locally only. Tag pushes appear in `pvc pushlog`.

## Stash

Put unfinished work aside, for example to make a quick hotfix, then bring it back:

```bash
pvc stash -m "half-done feature"   # files go back to the last commit
# ...fix, commit, push...
pvc stash list
pvc stash pop                      # bring the changes back (merged onto the new HEAD)
```

`pvc stash apply [N]` re-applies without removing, `pvc stash drop [N]` deletes. If popping conflicts with newer commits you get conflict markers, and the stash is kept until you `pvc stash drop` it. Stashes stay on your machine and are never pushed.

## Undoing changes

`pvc revert` never rewrites history: it always makes a **new commit**, so `pvc push` is a normal fast-forward and rolling back a deployed server is safe.

```bash
pvc revert HEAD                  # undo the last commit
pvc revert a1b2c3                # undo one earlier commit, keep everything after it
pvc revert --to a1b2c3           # make all files match version a1b2c3
pvc revert --to HEAD~3 app.py    # restore only app.py (or a directory) from 3 commits ago
pvc push                         # update the server
```

Find the commit with `pvc log` and check what it changed with `pvc diff <commit>~1 <commit>`.

- `pvc revert <commit>` undoes just that commit's changes. If later commits edited the same lines, you get conflict markers: fix them and `pvc commit -m "..."`, or `pvc merge --abort` to cancel.
- `pvc revert --to <commit>` makes the files exactly match that version (files added since then are removed). It refuses if it would overwrite files you've edited but not committed.

## How it works

- **Objects:** content-addressed by BLAKE3 of their uncompressed bytes, stored zstd-compressed in `.pvc/objects`.
- **Trees:** one object per directory (a Merkle tree, like Git). A commit points at a root tree, so a commit is a few hundred bytes, and unchanged directories are shared between commits and skipped during transfer. Merge commits have two parents.
- **Index:** `.pvc/index` caches each file's size, mtime and inode, so `status` and `commit` only re-read files that changed. Files modified in the last 2 seconds are never trusted from the cache (the "racy timestamp" problem Git also handles).
- **Transfer:** the sender walks each new commit's tree against its parent and sends only changed objects, oldest first. A changed file or directory is sent as a zstd delta that uses its previous version as a dictionary. Everything else in a batch is compressed together with zstd long-distance matching, so similar files compress against each other.
- **Key:** `base32(server public key ‖ 256-bit secret token)`. The client uses the public key to verify it is talking to the right server. The server checks the token in constant time.
- **Network:** QUIC with TLS 1.3 via iroh. Each request is one stream. The server reads and checks the 64-byte token before it reads any request data.
- **Relays:** by default pvc uses the public relay and discovery servers run by n0 (the iroh team). Relays forward encrypted packets and cannot read your code. You can self-host [`iroh-relay`](https://github.com/n0-computer/iroh), or skip relays entirely with `--addr`.

## Performance

pvc 0.2 vs Git 2.43, on real source trees (git commit signing off, release build, 2-core Linux VM, loopback network; median of several runs):

| | ripgrep (230 files) | tokio (890 files) | cargo (3,000 files) |
|---|---|---|---|
| first commit | **32 ms** / 62 ms | **80 ms** / 120 ms | **239 ms** / 331 ms |
| `status` | 4 ms / **3 ms** | 6 ms / **5 ms** | 22 ms / **18 ms** |
| commit 10 changed files | **9 ms** / 13 ms | **12 ms** / 15 ms | 38 ms / **34 ms** |
| `log` | 4 ms / **3 ms** | 4 ms / **3 ms** | 4 ms / **3 ms** |
| clone | **95 ms** / 166 ms | **216 ms** / 317 ms | **661 ms** / 796 ms |
| clone size on the wire | 0.70 MB / 0.70 MB | **1.36 MB** / 1.62 MB | **4.43 MB** / 5.01 MB |
| push 10 changed files | **22 ms** / 122 ms | **24 ms** / 129 ms | **49 ms** / 168 ms |
| repo size on disk | 0.85 MB / **0.75 MB** | 1.99 MB / **1.74 MB** | 6.47 MB / **5.51 MB** |

(pvc / git; **bold** = faster or smaller.) Git's on-disk size is after `git gc`. A small push carries a fixed QUIC/TLS handshake overhead of a few KB to a few tens of KB per connection; the changed data itself is sent as deltas. On a 15,000-file tree, Git is still ahead on `status` (pvc ~100 ms vs Git ~80 ms on this 2-core machine) and on clone size when many files are near-duplicates of each other (pvc doesn't do cross-file deltas yet).

## Security

Summary (details in [SECURITY.md](SECURITY.md)):

- All traffic is encrypted end-to-end. Server identity is pinned by the key, which prevents man-in-the-middle attacks.
- Every received object is hash-verified after decompression, with size limits against decompression bombs. Trees must be canonical, and their expanded size is checked in O(objects) against "tree bombs". File paths are validated: no `..`, no absolute paths, nothing inside `.pvc/` or `.git/`, including case and Unicode variants. pvc never writes through symlinks.
- Push is fast-forward only and never overwrites uncommitted changes on the receiving machine.
- Read-only keys, instant revocation, and key files stored with `0600` permissions.
- **Anyone with a read-write key can push code to your machine.** pvc never runs that code. Your build scripts, `npm install` or `make` might. Treat a read-write key like an SSH key.

## Limitations

- No cross-file delta compression yet (only file-vs-its-previous-version and whole-batch compression), so repos full of near-duplicate files are larger than with Git.
- Objects are stored one file each (no packfiles), and objects larger than 200 MB are refused, so pvc is not suited to large binary assets.
- No history rewriting or partial clones.
- Tested on Linux and macOS. Windows is untested.
- 0.2 changed the storage format. Repositories created by 0.1 must be re-created.

## Development

```bash
cargo test      # unit + network attack tests
cargo clippy
```

## License

[MIT](LICENSE)
