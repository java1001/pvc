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

Requires Rust 1.91+ (`rustup update`).

```bash
git clone https://github.com/java1001/pvc && cd pvc
cargo install --path .
```

## Quick start: laptop ↔ VPS

**On the VPS**

```bash
cd /srv/myapp
pvc init                     # prints a read-write KEY — keep it secret
pvc commit -m "initial"
pvc serve --port 7777        # open UDP 7777 in your firewall: ufw allow 7777/udp
```

**On your laptop**

```bash
mkdir myapp && cd myapp
pvc connect --key=<KEY> --addr <VPS_IP>:7777
pvc pull
# ...edit code...
pvc commit -m "add feature"
pvc push
```

`--addr` is optional. Without it, pvc finds the server through iroh's public discovery and relay service, which also works when both machines are behind NAT. To keep the key out of your shell history, use `PVC_KEY=<KEY> pvc connect` instead of `--key`.

**The other direction:** any machine can serve. Run `pvc key add` and `pvc serve` on the laptop, then `pvc connect` from the VPS.

## Commands

| Command | Description |
|---|---|
| `pvc init` | Create a repo in the current directory and print a read-write key |
| `pvc serve [--port N]` | Accept pull/push from machines that have a key |
| `pvc connect --key=K [--addr ip:port]` | Connect this directory to a remote (creates the repo if needed) |
| `pvc pull [branch]` | Fetch and update; merges automatically if both sides changed |
| `pvc push [branch]` | Send your commits (fast-forward only — pull first if the remote moved) |
| `pvc commit -m MSG` | Snapshot the whole working directory |
| `pvc status` | Show added (`+`), modified (`~`) and deleted (`-`) files |
| `pvc log` | Show history with dates; merge commits are marked `[merge]` |
| `pvc diff` | Working directory vs the last commit |
| `pvc diff A` | Commit `A` vs the working directory |
| `pvc diff A B` | Commit vs commit. `A`/`B` can be a branch, a hash prefix (4+ chars), or `HEAD~N` |
| `pvc diff --remote` | Your branch vs the remote's, without changing anything locally |
| `pvc diff ... --stat` / `-- path/` | Summary only / limit to files or folders |
| `pvc switch <branch>` | Switch to a branch, creating it if needed |
| `pvc merge <branch>` | Merge another branch into the current one |
| `pvc merge --abort` | Cancel an in-progress merge |
| `pvc key add [--ro]` | Create a new key (`--ro` = pull only) |
| `pvc key list` | List keys |
| `pvc key revoke <prefix>` | Revoke a key by the first 8 characters of its token (takes effect immediately) |

Files matched by `.gitignore` or `.pvcignore` are not tracked. `.git/` and `.pvc/` are never tracked.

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

## How it works

- **Storage:** content-addressed objects in `.pvc/objects` (BLAKE3). A commit is a JSON snapshot of the whole file tree. Merge commits have two parents.
- **Key:** `base32(server public key ‖ 256-bit secret token)`. The client uses the public key to verify it is talking to the right server. The server checks the token in constant time.
- **Transport:** QUIC with TLS 1.3 via iroh. Each request is one stream. The server reads and checks the 64-byte token before it reads any request data.
- **Relays:** by default pvc uses the public relay and discovery servers run by n0 (the iroh team). Relays forward encrypted packets and cannot read your code. You can self-host [`iroh-relay`](https://github.com/n0-computer/iroh), or skip relays entirely with `--addr`.

## Security

Summary (details in [SECURITY.md](SECURITY.md)):

- All traffic is encrypted end-to-end. Server identity is pinned by the key, which prevents man-in-the-middle attacks.
- Every received object is hash-verified. File paths are validated: no `..`, no absolute paths, nothing inside `.pvc/` or `.git/`, including case and Unicode variants. pvc never writes through symlinks.
- Push is fast-forward only and never overwrites uncommitted changes on the receiving machine.
- Read-only keys, instant revocation, and key files stored with `0600` permissions.
- **Anyone with a read-write key can push code to your machine.** pvc never runs that code. Your build scripts, `npm install` or `make` might. Treat a read-write key like an SSH key.

## Limitations

- Commits are full snapshots. Identical files are stored once, but there is no compression or delta encoding yet, so this is not suited to huge repos or large binary assets.
- No history rewriting, tags, or partial clones.
- Tested on Linux and macOS. Windows is untested.

## Development

```bash
cargo test      # unit + network attack tests
cargo clippy
```

## License

[MIT](LICENSE)
