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

## Push rules

- Fast-forward only. The new commit must descend from the server's current branch head, verified on the server.
- Every commit and file in the pushed history must be present and hash-verified before the branch moves.
- Pushes are serialized, and `old` must match the current ref (compare-and-swap).
- If the pushed branch is checked out, the server refuses when its working directory has uncommitted changes.

## Tests

`cargo test` runs regression tests for:

- case/Unicode variants of `.pvc`/`.git`, traversal, absolute and malformed paths
- writing or deleting through symlinked directories, and writing through a symlinked file
- commits with malformed parent hashes or forbidden paths
- terminal escape sanitization
- **over the network, against a live server:** wrong token with a 64 MB body (rejected immediately), 200 random/truncated requests plus an oversized length prefix (server survives), read-only key attempting writes, read-write key pushing paths like `../x` and `.PVC/tokens.json`, a non-fast-forward history rewrite, a stale `old` ref, and a commit referencing missing files

Dependencies are checked with `cargo audit`. At the time of writing there are no known vulnerabilities. The only warning is an unmaintained transitive dependency (`chrono`), pulled in by iroh on Windows only.

## Known limitations

- Rate limiting of failed key attempts is per connecting node ID, which an attacker can rotate. The 256-bit token is what makes guessing infeasible.
- An authenticated client can send requests up to 256 MB, which could be used to exhaust memory. Only give keys to machines you trust.
- By default, discovery and relaying use n0's public infrastructure, which sees connection metadata (IP addresses, node IDs) but not content. Use `--addr` or a self-hosted relay to avoid this.
