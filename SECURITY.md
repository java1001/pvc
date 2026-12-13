# Security

pvc is experimental and has **not** been independently audited. This document describes what pvc protects against, what it doesn't, and how it is tested.

## Reporting a vulnerability

Please don't open a public issue. Use GitHub's private vulnerability reporting (Security → Report a vulnerability) on this repository.

## Threat model

| Attacker | Protected? | How |
|---|---|---|
| Network observer (public Wi-Fi, ISP, relay operator) | ✅ | QUIC + TLS 1.3 end-to-end. Relays only forward encrypted packets. |
| Man-in-the-middle impersonating the server | ✅ | The key contains the server's public key. The client refuses any other peer. |
| Internet scanner without a key | ✅ | The 256-bit token is checked (constant time) before any request data is read. A wrong token gets an error after 64 bytes, and the server delays its reply by 1 s. |
| Holder of a **read-only** key | ✅ | Can pull. Upload/push requests are rejected. |
| Holder of a **read-write** key trying to escape the repo | ✅ | See "Path safety" below. |
| Holder of a **read-write** key pushing malicious code | ❌ | By design they can change your code. pvc never executes anything, but your build or install scripts might. |
| Malicious server sending bad data to a client | ✅ | Objects are hash-verified, only requested objects are accepted, and paths are validated before checkout. Output is sanitized against terminal escape injection. |
| Someone with shell access to either machine | ❌ | Keys are in `.pvc/` (mode `0600`), but objects are stored unencrypted, like Git. |

## Path safety

Every path in a received commit must pass all of these checks before any file is touched:

- relative, in canonical `a/b/c` form: no empty segments, `.` or `..`, no leading `/`
- no `\`, `:` or control characters
- no segment equal to `.pvc` or `.git` **after case folding, removal of Unicode default-ignorable characters, and trimming of trailing dots/spaces** (protects case-insensitive macOS/Windows filesystems; cf. Git CVE-2014-9390)
- no parent directory inside the repo may be a symlink. An existing symlink at the target file is replaced, never written through.

Branch names are limited to `[A-Za-z0-9._-]`. Object IDs must be 64 lowercase hex characters.

## Malformed data

- **Decompression bombs:** objects are capped at 200 MB and batches at 256 MB after decompression. Frames that declare their size are decoded into a buffer of exactly that size, so a frame that lies fails instead of growing.
- **Tree bombs:** a tiny DAG of trees can expand to billions of paths. Before checkout, pvc counts the files a tree adds relative to its parent with memoization (O(unique objects)) and rejects anything above 1,000,000 files, 250,000 directories or depth 128.
- **Canonical trees:** entries must be sorted, unique, use known kinds, and contain no empty sub-directories. Names are validated individually (no `/`, `..`, control characters, `.pvc`/`.git` variants).
- **Deltas:** the base must already be present on the receiver, and the reconstructed object must match its hash.

## Audit log

The server prints every pull and push with the key's name and the client's node ID, and appends accepted pushes to `.pvc/pushlog` (JSON lines). The log identifies the **key**, not a person: anyone holding a leaked key appears under that key's name. The log is a plain file on the server, so anyone with shell access there can edit it.

## Hooks

- The post-push hook lives in `.pvc/hooks/`, which is never tracked or transferred, and pushed trees can't contain `.pvc` paths. So a push can't create or change a hook. Only someone with shell access on the server can.
- A hook that is not executable, or that any user can write to, is refused and the refusal is logged.
- The hook runs as the pvc service user, in its own process group, one run at a time, killed after 1 hour. Its output goes to a temporary file (not a pipe), so a background process it starts can't hang later runs. Output is sanitized when shown by `pvc hooklog` or streamed to `pvc push`. Only read-write keys can follow hook output or read the hook log remotely, since builds may print secrets.
- **Deploy-on-push means pushed code gets executed** by your build (`pip install`, `npm install`, `make`, …). Treat read-write keys as deploy credentials, and keep deploy scripts outside the repository, where a push can't modify them.

## Push rules

- Fast-forward only. The new commit must descend from the server's current branch head, verified on the server.
- Every commit and file in the pushed history must be present and hash-verified before the branch moves.
- Pushes are serialized, and `old` must match the current ref (compare-and-swap).
- If the pushed branch is checked out, every file the push would write or delete must currently hold the last committed version (or already the new one). Otherwise the push is refused and the file is kept. This includes untracked and ignored files at incoming paths, and files sitting where an incoming directory must be created. Untracked files the push doesn't touch are left alone.

## Tests

`cargo test` runs regression tests for:

- case/Unicode variants of `.pvc`/`.git`, traversal, absolute and malformed paths
- writing or deleting through symlinked directories, and writing through a symlinked file
- commits with malformed parent hashes or forbidden paths
- terminal escape sanitization
- tree round-trip determinism, the stat index catching same-size edits, `.gitignore`/`.pvcignore` semantics (nested files, `!` whitelists, ignored directories), diff-based checkout (add/modify/delete, file ↔ directory), and the checkout guard (edited, untracked and ignored files at incoming paths are never overwritten)
- delta round-trip, tampered deltas, frames that aren't zstd or don't match their hash
- **over the network, against a live server:** a 300 MB decompression bomb, a 300 MB batch bomb, a 2^40-file tree bomb (rejected in well under a second), unsorted/duplicate/empty/unknown-kind tree entries, forbidden names in trees (`..`, `.PVC`, `a/b`, ...), deltas against missing bases, wrong token with a 64 MB body (rejected immediately), 200 random/truncated requests plus an oversized length prefix (server survives), read-only key attempting writes, read-write key pushing paths like `../x` and `.PVC/tokens.json`, a non-fast-forward history rewrite, a stale `old` ref, and a commit referencing missing files

Dependencies are checked with `cargo audit`. At the time of writing there are no known vulnerabilities. The only warning is an unmaintained transitive dependency (`chrono`), pulled in by iroh on Windows only.

## Known limitations

- Rate limiting of failed key attempts is per connecting node ID, which an attacker can rotate. The 256-bit token is what makes guessing infeasible.
- An authenticated client can send requests up to 256 MB, which could be used to exhaust memory. Only give keys to machines you trust.
- By default, discovery and relaying use n0's public infrastructure, which sees connection metadata (IP addresses, node IDs) but not content. Use `--addr` or a self-hosted relay to avoid this.
