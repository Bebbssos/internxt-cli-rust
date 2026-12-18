# TODO / Roadmap

Remaining work for the Rust port. For what's **already** implemented, see
[README.md](README.md).

> When an item is implemented, **remove it from this file** (don't tick it off) —
> what's done belongs in README.md / CLAUDE.md, not here.

## Upstream baseline (what we ported from)

Reference sources live in `./upstream` (git-ignored). Fetch them with
`./scripts/fetch-upstream-sources.sh`. The port is based on these exact commits —
diff upstream against them to find changes worth pulling in.

| Package | Repo | Pinned commit | Tag / version | Commit date |
|---|---|---|---|---|
| cli | github.com/internxt/cli | `614d2433655ea07316e4f5306186770cbcfabd8c` | v1.6.13 | 2026-12-01 |
| inxt-js | github.com/internxt/inxt-js | `d5e81255725f8f6a241279da86fd05aa54b59724` | v3.3.6 | 2026-11-13 |
| lib | github.com/internxt/lib | `76bb055332765beb65cb7cb519c9900a516af5a0` | v1.5.2 | 2026-07-30 |
| sdk | github.com/internxt/sdk | `1ef1cdd97e4226b1674af7e4864f0d9fc169d066` | v1.29.1 | 2026-11-24 |

> Note: every pin is a release tag. The sdk pin is v1.29.1, the version the
> published cli 1.6.13 depends on (later cli commits bump it to 1.29.4, which
> only changes auth registration fields and sharing). What changed from the previous baseline
> (cli v1.6.7 / sdk v1.17.17) and how ixr followed is in
> [docs/UPSTREAM-SYNC-1.6.13.md](docs/UPSTREAM-SYNC-1.6.13.md).

## Missing commands

- `config` — show/set config
- `logs`
- `webdav-config`, `webdav start|stop|status`, `add-cert` — the daemon-style WebDAV
  management commands. The **server itself is ported** as `serve webdav` (foreground
  command, see README); these subcommands are intentionally deferred pending a decision
  on whether to add a background/daemon mode. Command names are left free for them.

## Feature gaps in already-ported commands

### Auth
- SSO login drops the kyber private key (universal link never carries it; the
  refresh endpoint returns it still-encrypted, no password to decrypt). ecc-only
  workspaces work; hybrid-Kyber workspaces need `login-legacy`. Matches upstream.
- Login with generated PGP/Kyber keys (`/auth/cli/login/access`). We use
  `/auth/login/access` WITHOUT keys; fine for existing accounts (the server
  returns the stored keys), but registration / key-update paths are unsupported.

### Upload
- ~~Thumbnail generation + upload (`ThumbnailService`).~~ **Done** — core `thumbnail`
  module (feature `thumbnails`, default-on) decodes/resizes/encodes a 300x300 PNG via
  the `image` crate and `POST /files/thumbnail`; wired into `upload-file` + `upload-folder`
  (best-effort, never fails the upload). Only image sources (jpg/png/webp/gif/tiff), as in upstream.
  PDF thumbnails still TODO (upstream also never generates them — its PDF set is unused).
  Serve backends (WebDAV/FUSE/SMB/NFS/SFTP) also upload thumbnails on write (upstream only
  does WebDAV; the rest are our backends). `IXR_THUMBNAILS=0` disables everywhere.
- Retry with backoff on transient failures (`uploadFileWithRetry`, MAX_RETRIES/DELAYS_MS).
- Name-collision pre-flight on upload — **the `--overwrite` half is done**; the
  skip half isn't. `-o/--overwrite` on `upload file` (ported from upstream) and on
  `upload folder` (ours; upstream has no such flag there) runs `check_duplicate_files`
  before any bytes move and replaces the colliding entry in place instead of
  letting the create fail with a 409. `upload folder` batches it — one
  existence request per destination folder, chunked at 200 names like drive-web
  does on the same endpoint. What's left:
  - The *other* opt-in shape: `--skip-existing` / `--no-clobber`, i.e. leave the
    remote copy alone rather than replacing it. Same pre-flight, opposite branch —
    `commands::find_existing_files` already returns everything it needs, so this is
    a flag and a `continue`, not new plumbing. Worth pairing with a count in the
    summary ("N skipped") the way `filesOverwritten` reports replacements.
  - Folder-name collisions (`check_duplicate_folders`) are still unused: the folder
    tree relies on `create_folder_with_retry` reusing an existing folder off the
    "already exists" error path. Fine, but it's a round trip per collision.
  - The place a pre-flight would pay off without any new flag is core's
    `transfer::find_existing_folder`, on `create_folder`'s "already exists" error
    path — a core change, not a CLI one.
- HMAC on upload (sdk now stores hmac on upload — see sdk commit; node inxt-js
  passes `hmac: undefined`, so we skip it. Revisit if server starts requiring it.)

### Download
- Range / resume support (`RangeOptions`, partial download with CTR offset IV math).
- Shared-link / token download (`getDownloadLinks(..., token)`).
- Multi-shard parallel download (we download shards sequentially).

### WebDAV
- `COPY` returns `501` (upstream also stubs it). `PROPPATCH` is answered like upstream: a
  207 refusing every property (no custom property store).
- `--timeout` is accepted but not wired to a request-timeout layer (upstream sets
  `server.requestTimeout`). Add a tower `TimeoutLayer` if needed.
- No local drive cache / path→uuid database (upstream uses sqlite); every resolution walks
  the folder tree. Fine for typical trees; could be slow for very large/deep folders.
- ~~No thumbnail upload on PUT.~~ **Done** — PUT registers an image thumbnail like
  upload-file. A thumbnailable image is spooled to a temp file even in streaming mode
  (the thumbnail needs the bytes after the main upload); non-image / thumbnails-off PUTs
  keep the pure streaming path.
- Range GET decrypts from the start and discards the prefix (CTR is continuous); a
  large offset still downloads+decrypts the skipped bytes. Proper CTR-offset seeking
  would avoid that (same math as the Download range item).
- HTTPS lives behind the `webdav-tls` feature (rustls + rcgen self-signed / custom cert).

### FUSE mount (`mount`, beyond upstream — no official equivalent)
- Writes buffer the whole file to a temp file and upload on `release` (Internxt has no
  partial update). `fsync` does **not** upload — a crash before `release` loses buffered
  writes. Could upload-on-fsync for durability at a re-upload cost.
- `setattr(size)` truncation only takes effect against an **open** write handle; a bare
  `truncate(2)` on a closed file updates local metadata only (no Drive rewrite).
- Read-modify-write of a large existing file downloads the whole file first (materialize),
  then re-uploads it whole. Fine for typical edits; heavy for huge files.
- No `--timeout`. Thumbnails ARE uploaded on write (from the whole-file temp). macOS/FreeBSD
  build the same way but are untested here (developed/verified on Linux, pure-rust `fuser`
  mount path). Windows (WinFSP via `winfsp_wrs`) is a separate, path-based implementation
  (`src/fuse/windows.rs`, no shared inode table with the Unix side) — untested end-to-end,
  only verified against `winfsp_wrs`'s API surface by reading its source; a real Windows +
  WinFsp run is the first real test.

### SMB/CIFS (`serve smb`, beyond upstream — no official equivalent, experimental, feature default-off)
- Shares the whole-file write + streaming/ranged read model with FUSE; RMW of a large file
  materializes then re-uploads; no partial update.
- Built on `smb-server`, pulled as a **git dependency** on a fork
  (`github.com/Bebbssos/rust-smb-server`) with two fixes: upstream 0.4.1 doesn't re-export the
  `ShareBackend`/`Handle` trait types (can't be implemented downstream unpatched), and QUERY_INFO
  returned a per-open volatile id (stale-handle on the Linux cifs client). Switch back to a
  crates.io release once the fork's PR lands upstream.
- Auth is a single username/password (or anonymous). Multi-user shares / per-user ACLs are
  possible (the crate supports them) but not wired to CLI flags.
- Default port 4445 (445 needs root/admin). No SMB-over-QUIC, no DFS, no change-notify beyond
  what the crate provides. Verified on Linux via `smbclient` (list / get / put / rename / del /
  mkdir / rmdir, 41MB multi-shard read + 512KB write round-trip md5-identical).

### Infrastructure / parity
- SDK-style request retry layer (node `SdkManager` maxRetries: 3).
- Local drive cache (node uses better-sqlite3 / typeorm `internxt-cli-drive.db`).

## CLI surface for the new core endpoints (planned)

`internxt-core` gained a batch of Drive endpoints (core PRs #10-#17: path lookup,
typed file limits, file versions, folder tree/stats/duplicate checks, recents,
public keys, workspace admin, sharings). The engine side is done and the `dev`
branch tracks core's git `main`; what follows is the CLI-side surface that uses
them. One PR each, all based on `dev`.

- **Creating a share** - `shared` ships the read side plus `revoke`, but not
  sharing an item out: `POST /sharings` (and the invite flow) wraps the item
  key for the recipient's public key, or for a link password, and core has no
  such wrapping yet. Needs the core side first, then `shared create` /
  `shared invite` here. Core already has the other half — `get_user_public_key`
  (`GET /users/public-key/{email}`), unused until this lands.

## Positional targets on the rest of the commands

Every command that acts on **one** Drive item now takes it positionally as well
as via `--id`/`--path` (`list`, `du`, `tree`, `download file|folder`, `trash
file|folder`, `delete [permanently] file|folder`, `thumbnail *`, `versions`,
`shared info|revoke`, `id-from-path`, `path-from-id`). The commands that name
**two** targets still take flags only, because each needs a decision rather than
a mechanical change:

- `move file|folder <ITEM> <DESTINATION>` and
  `trash restore file|folder <ITEM> <DESTINATION>` — `mv` semantics, the obvious
  pair to do next.
- `rename file|folder <ITEM> <NEW_NAME>` — the second positional would replace
  `-n/--name`, so decide whether the flag stays as an alternative.
- `create folder <PATH>` — a single path carrying parent *and* new name
  (`/a/b/new`), replacing the `-n` + `-p` pair. Needs a rule for a bare name
  (root-relative?) and for a trailing slash.
- `upload file|folder <LOCAL> [DEST]` — the only case where the first
  positional is a **local** path and the second a Drive one; `cp`-like, but
  worth being deliberate about since every other positional in the CLI is a
  Drive target.
- `sync up|down` and `compare folder` take a local *and* a remote side at once;
  a bare positional reads ambiguously there, so they may be better left as-is.

## Beyond-upstream feature ideas (not in the official CLI)

- sync-down `--delete=trash` → OS trash (needs a cross-platform trash lib; currently errors).
