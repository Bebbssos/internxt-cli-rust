# How the official Internxt CLI works (upstream reference)

A code-derived description of the official Node/TypeScript Internxt CLI ("upstream"), written
so an agent can compare `ixr` against it without re-reading the upstream sources. Everything
here was read from **source code, not from upstream's README or docs**. Claims carry
`file:line` citations relative to `./upstream` (git-ignored; recreate with
`./scripts/fetch-upstream-sources.sh`).

## Versions this describes

| Component | Version | Role |
|---|---|---|
| `@internxt/cli` | **1.6.13** (git tag `v1.6.13`, released 2026-12-01; latest on npm as of 2026-12-16) | The CLI itself |
| `@internxt/sdk` | **1.29.1** (pinned by the CLI 1.6.13 release) | Drive API and Network API HTTP client, download orchestration |
| `@internxt/inxt-js` | **3.3.6** | Performs all uploads (encryption + HTTP), file key derivation |
| `@internxt/sdk` nested in inxt-js | **1.16.2** | Issues the start/finish-upload calls |
| `@internxt/lib` | **1.5.2** | AES-GCM key wrapping, JWT expiry checks, email validation |

These are exactly the versions `./scripts/fetch-upstream-sources.sh` checks out, so every
`file:line` citation resolves against a fresh fetch. Newer SDK releases (1.29.4 at the
time of writing) only changed `src/auth` registration fields and `src/drive/share`;
nothing cited here.

Other runtime versions that matter: `@oclif/core` 5.1.12, express 5.3.0, pm2 7.1.x,
`openpgp` 6.3.2, `bip39` 3.1.x, `uuid` 14.0.3, `sharp` 0.35.5 (optional).

## Documents

| File | Covers |
|---|---|
| [01-auth-session-crypto.md](01-auth-session-crypto.md) | `login`, `login-legacy`, `logout`, `whoami`, `config`, `logs`, `add-cert`; password hashing, mnemonic and private-key decryption, the credentials file, token refresh, prerun hooks, HTTP headers, error and retry handling |
| [02-drive-commands.md](02-drive-commands.md) | `list`, `create-folder`, `move-*`, `rename-*`, `trash-*`, `delete-permanently-*`; flag/prompt/validation rules shared by all commands; pagination; output and `--json` shapes |
| [03-transfers-file-encryption.md](03-transfers-file-encryption.md) | `upload-file`, `upload-folder`, `download-file`, thumbnails; file-content encryption, key derivation, multipart, the Network (bridge) API |
| [04-webdav-docker.md](04-webdav-docker.md) | `webdav`, `webdav-config`; the WebDAV server (every method handler, exact XML, status codes), the sqlite path cache, the Docker entrypoint and health check |

Each file ends with a numbered list of notable or surprising behaviours, and a list of
what could not be confirmed from client code. Markers used:

- **UNVERIFIED**: depends on server behaviour or a library default that was not confirmed.
- **INFERRED**: follows from reading the code but was not executed.

Nothing in these docs was tested against the live API.

## Architecture in one page

- **Framework**: oclif. Entry `bin/run.js` loads the `.env` shipped inside the npm
  package (dotenv does not override real environment variables), then runs oclif.
  Each command is one file in `src/commands/`.
- **Two prerun hooks**, in order, before every command:
  1. `version_check`: `GET /clients/compatibility`, 2 s timeout, cached 6 h on disk;
     blocks the command when the API says `unsupported`.
  2. `auth_check`: loads and validates stored credentials, refreshes the token when
     half its lifetime has passed, initialises the SDK and the sqlite database.
     Skipped for `whoami`, `login`, `login-legacy`, `logout`, `logs`, `webdav`,
     `webdav-config`, `autocomplete`.
- **Two backends**:
  - **Drive API**, `DRIVE_NEW_API_URL` = `https://gateway.internxt.com/drive`.
    Metadata, auth, users. `Authorization: Bearer <JWT>`.
  - **Network ("bridge") API**, `NETWORK_URL` = `https://gateway.internxt.com/network`.
    File content. `Authorization: Basic base64(bridgeUser:sha256hex(userId))`. It
    hands out presigned URLs; ciphertext is PUT/GET there with no auth header.
- **Headers on every API request**: `internxt-client: internxt-cli`,
  `internxt-version: 1.6.13`, `x-internxt-desktop-header: <DESKTOP_HEADER>`,
  `content-type: application/json; charset=utf-8` (also on GET). Uploads add
  `lib: inxt-js`; the download-links call adds `x-api-version: 2`.
- **Everything is addressed by UUID.** Commands take file/folder UUIDs, never paths.
  Only the WebDAV server resolves paths (`GET /files/meta?path=`, `GET /folders/meta?path=`).
- **One account, no workspaces.** Workspaces were removed in 1.6.9; the Kyber
  hybrid-decrypt code is still present but has no callers.

## Commands

All commands accept `--json`, `-x/--non-interactive` (env `INXT_NONINTERACTIVE`) and
`--debug` (env `INXT_DEBUG`). Aliases replace `-` with `:` (`upload:file`,
`trash:restore:file`); `list`, `login`, `login-legacy`, `logout`, `whoami`, `config`,
`logs`, `webdav`, `webdav-config` have none.

| Command | What it does | API calls | Details |
|---|---|---|---|
| `login` | SSO via browser and a one-shot local HTTP callback server | `GET /users/cli/refresh` | 01 §2.1 |
| `login-legacy` | Email + password (+ 2FA) login | `POST /auth/login` (twice), `POST /auth/cli/login/access` | 01 §2.2, §3 |
| `logout` | Invalidate session, truncate credentials file | `GET /auth/logout` | 01 §2.3 |
| `whoami` | Show logged-in user; refreshes or clears the session | `GET /users/cli/refresh` (if due) | 01 §2.4 |
| `config` | Email, name, root folder id, used/available space | `GET /users/usage`, `GET /users/limit` | 01 §2.5 |
| `logs` | Print the log directory path | none | 01 §2.6 |
| `add-cert` | Trust the WebDAV self-signed cert in the OS store | none (runs a shell/PowerShell script) | 04 §2.3 |
| `list` | List a folder | `GET /folders/v2/content/{uuid}/folders`, `.../files` (cursor-paged) | 02 §2.1 |
| `create-folder` | Create a folder | `POST /folders` | 02 §2.2 |
| `move-file` / `move-folder` | Move to another folder | `PATCH /files/{uuid}` / `PATCH /folders/{uuid}` | 02 §2.3-2.4 |
| `rename-file` / `rename-folder` | Rename | `PUT /files/{uuid}/meta` / `PUT /folders/{uuid}/meta` | 02 §2.5-2.6 |
| `trash-file` / `trash-folder` | Move to trash | `POST /storage/trash/add` | 02 §2.7-2.8 |
| `trash-list` | List everything trashed, account-wide and flat | `GET /folders/sync`, `GET /files/sync` with `status=TRASHED` | 02 §2.9 |
| `trash-clear` | Empty the trash | `DELETE /storage/trash/all` | 02 §2.10 |
| `trash-restore-file` / `trash-restore-folder` | Restore, implemented as a move (default: root) | `PATCH /files/{uuid}` / `PATCH /folders/{uuid}` | 02 §2.11-2.12 |
| `delete-permanently-file` / `delete-permanently-folder` | Delete a live (non-trashed) item, bypassing trash | `GET .../{uuid}/meta`, `DELETE /files/{uuid}` / `DELETE /folders/{uuid}` | 02 §2.13-2.14 |
| `upload-file` | Encrypt and upload one file | `GET /files/limits`, Network start/PUT/finish, `POST /files` (or `PUT /files/{uuid}` with `--overwrite`), `POST /files/thumbnail` | 03 §4 |
| `upload-folder` | Upload a directory tree | `POST /folders` per folder, then as `upload-file` per file | 03 §5 |
| `download-file` | Download and decrypt one file | `GET /files/{uuid}/meta`, Network `GET /buckets/{b}/files/{id}/info`, shard GETs | 03 §6 |
| `webdav <enable\|disable\|restart\|status>` | Run the WebDAV server under pm2 | `GET /users/cli/refresh` (if due) | 04 §2.1 |
| `webdav-config` | Edit `~/.internxt-cli/config.webdav.inxt` | none | 04 §2.2 |

oclif plugins add `autocomplete` and `help`, and an npm update notifier
(`@oclif/plugin-warn-if-update-available`, registry check every 6 h).

Not in upstream 1.6.13: workspaces, multiple accounts, sync, FUSE/SMB/NFS/SFTP, folder
download, path-based arguments, COPY, sharing, a thumbnail kill switch.

## Every endpoint upstream calls

Drive API (`DRIVE_NEW_API_URL`), Bearer unless noted:

| Method + path | Body / query | Why | Callers |
|---|---|---|---|
| `GET /clients/compatibility` | none; no auth | Block or warn outdated clients | prerun hook; WebDAV server every 5 min |
| `POST /auth/login` | `{email}`; no auth | Get encrypted salt (`sKey`) and whether 2FA is on | `login-legacy` |
| `POST /auth/cli/login/access` | `{email, password, tfa?, keys}`; no auth | Authenticate; returns user, encrypted mnemonic and keys, JWT | `login-legacy` |
| `GET /users/cli/refresh` | none | New JWT and current user object | `login`, `whoami`, prerun hook, WebDAV |
| `GET /auth/logout` | none | Server-side logout | `logout` |
| `GET /users/usage` | none | Used bytes (`total`) | `config`, WebDAV root PROPFIND |
| `GET /users/limit` | none | Space limit (`maxSpaceBytes`) | `config`, WebDAV root PROPFIND |
| `GET /files/limits` | none | `maxUploadFileSize` pre-check | every upload (cached 15 min) |
| `GET /folders/v2/content/{uuid}/folders` | `limit=1000&order=ASC[&cursor]` | List subfolders | `list`, PROPFIND |
| `GET /folders/v2/content/{uuid}/files` | same | List files | `list`, PROPFIND |
| `GET /folders/sync`, `GET /files/sync` | `updatedAt=1970-01-01T00:00:00.000Z` or `cursor`; `status=TRASHED`; `limit=1000` | Enumerate trashed items | `trash-list` |
| `GET /folders/{uuid}/meta` | none | Folder metadata, existence check | `delete-permanently-folder`, WebDAV (cached uuid) |
| `GET /files/{uuid}/meta` | none | File metadata (bucket, fileId, size, name) | `download-file`, `delete-permanently-file`, WebDAV (cached uuid) |
| `GET /folders/meta?path=` | url-encoded path | Path to folder | WebDAV only |
| `GET /files/meta?path=` | url-encoded path | Path to file | WebDAV only |
| `POST /folders` | `{plainName, parentFolderUuid}` | Create folder | `create-folder`, `upload-folder`, MKCOL, auto-created parents |
| `POST /folders/content/{uuid}/folders/existence` | `{plainNames:[name]}` | Adopt a folder that already exists | WebDAV parent creation only |
| `POST /folders/content/{uuid}/files/existence` | `{files:[{plainName,type}]}` | Find the file to overwrite | `upload-file --overwrite` |
| `POST /files` | `{plainName, type, size, folderUuid, fileId?, bucket, encryptVersion:"03-aes", creationTime?, modificationTime?}` | Register an uploaded file in Drive | uploads, WebDAV PUT |
| `PUT /files/{uuid}` | `{fileId, size}` | Replace a file's content in place | `upload-file --overwrite`, WebDAV PUT |
| `POST /files/thumbnail` | `{fileUuid, maxWidth:300, maxHeight:300, type:"png", size, bucketId, bucketFile, encryptVersion:"03-aes"}` | Register a thumbnail | uploads, WebDAV PUT |
| `PATCH /files/{uuid}`, `PATCH /folders/{uuid}` | `{destinationFolder[, name, type]}` | Move (and rename, WebDAV only) | `move-*`, `trash-restore-*`, MOVE |
| `PUT /files/{uuid}/meta` | `{plainName, type}` | Rename file | `rename-file`, MOVE |
| `PUT /folders/{uuid}/meta` | `{plainName}` | Rename folder | `rename-folder`, MOVE |
| `POST /storage/trash/add` | `{items:[{uuid, type}]}` | Trash | `trash-*`, WebDAV DELETE / MOVE overwrite |
| `DELETE /storage/trash/all` | none | Empty trash | `trash-clear` |
| `DELETE /files/{uuid}`, `DELETE /folders/{uuid}` | none | Permanent delete | `delete-permanently-*`, WebDAV with `deleteFilesPermanently` |

Network API (`NETWORK_URL`), Basic auth:

| Method + path | Body / query | Why |
|---|---|---|
| `POST /v2/buckets/{bucket}/files/start?multiparts={n}` | `{uploads:[{index:0,size}]}` | Get presigned upload URL(s), shard `uuid`, `UploadId` |
| `PUT <presigned url>` | ciphertext | Upload content (must answer 200) |
| `POST /v2/buckets/{bucket}/files/finish` | `{index:<64 hex>, shards:[{hash, uuid[, UploadId, parts]}]}` | Commit; returns the bridge file `id` that becomes Drive's `fileId` |
| `GET /buckets/{bucket}/files/{fileId}/info` (+ `x-api-version: 2`) | none | Get `index` and presigned shard URLs for download |
| `GET <shard url>` | optional `Range` | Download ciphertext |

Other outbound traffic: the browser login page at
`${DRIVE_WEB_URL}/login?universalLink=true&redirectUri=<base64>`, and the npm registry
for the update notifier.

## Where encryption happens

All of it is client-side, in the CLI process. The server never sees the password, the
mnemonic or file plaintext. File and folder **names are not encrypted by the CLI**: it
sends `plainName` and ignores the server's `name` field.

| What | Algorithm | Key | Where |
|---|---|---|---|
| Password sent at login | PBKDF2-HMAC-SHA1, 10000 iterations, 32 bytes, salt hex-decoded, output hex; then wrapped with the text cipher below | `APP_CRYPTO_SECRET` | `cli/src/services/crypto.service.ts`; 01 §3 |
| Text cipher (salt `sKey`, password hash, mnemonic, credentials file) | AES-256-CBC, CryptoJS/OpenSSL `Salted__` + 8-byte salt, MD5 `EVP_BytesToKey`, **hex** encoded | `APP_CRYPTO_SECRET` (a constant shipped in upstream's `.env`), or the plain password for the mnemonic | 01 §3.1 |
| PGP / Kyber private keys | AES-256-GCM, PBKDF2-HMAC-SHA512 2145 iterations, base64 of `salt(64) ‖ iv(16) ‖ tag(16) ‖ ct` | the plain password | `@internxt/lib` `aes`; 01 §3.2 |
| File content | AES-256-CTR, no padding, no auth tag | `SHA512(SHA512(seed ‖ unhex(bucketId))[0..32] ‖ index)[0..32]`, `seed` = BIP39 seed of the mnemonic, `index` = 32 random bytes, IV = `index[0..16]` | encrypt: inxt-js `uploadV2.ts`; decrypt: `cli/src/services/crypto.service.ts`; 03 §2 |
| Content hash sent on upload | `RIPEMD160(SHA256(ciphertext))`, whole file, hex | n/a | inxt-js `Hasher.ts`; 03 §2.4. Never verified on download |
| Network API password | `sha256hex(userId)` | n/a | 03 §1.2 |
| Credentials file `~/.internxt-cli/.inxtcli` | the text cipher over `JSON.stringify({user, token})`; the mnemonic inside is in clear | `APP_CRYPTO_SECRET` (shipped with the package, so this is obfuscation, not secrecy) | 01 §4 |

## Local state

Everything lives under `~/.internxt-cli/`:

| Path | Content |
|---|---|
| `.inxtcli` | Encrypted credentials: one account, one JWT. Truncated (not deleted) on logout |
| `client-compatibility.json` | Cached compatibility verdict |
| `config.webdav.inxt` | WebDAV settings, plain JSON, including the custom-auth password |
| `certs/cert.crt`, `certs/priv.key` | Self-signed WebDAV certificate |
| `internxt-cli-drive.db` | sqlite path-to-uuid cache, used only by WebDAV, wiped at each server start |
| `logs/` | winston JSON logs for the CLI and the WebDAV server |

## Environment variables

| Variable | Effect |
|---|---|
| `DRIVE_NEW_API_URL`, `NETWORK_URL`, `DRIVE_WEB_URL` | Endpoint overrides |
| `APP_CRYPTO_SECRET`, `APP_MAGIC_IV`, `APP_MAGIC_SALT`, `DESKTOP_HEADER` | Crypto constants and client header. Defined in upstream's `.env.template`; values are not reproduced in these docs |
| `INXT_USER`, `INXT_PASSWORD`, `INXT_TWOFACTORCODE`, `INXT_OTPTOKEN` | Flag fallbacks for `login-legacy` only |
| `INXT_LOGIN_SERVER_PORT` | `login --port` |
| `INXT_NONINTERACTIVE`, `INXT_DEBUG` | Common flags |
| `INXT_SKIP_VERSION_CHECK` | Skip the compatibility check |
| `INXT_SQLITE_JOURNAL_MODE` | `WAL` (default) or `DELETE` |
| `INXT_RUNTIME=docker` | Changes update-instruction text |
| `WEBDAV_*` | Docker entrypoint only; see 04 §8.2 |

## Behaviours most likely to matter when comparing with ixr

These cut across the four documents. Each is explained where cited.

1. The SDK's 429 retry (`maxRetries: 3`) never fires: the error it inspects has no
   `headers` field. There is no 401-triggered refresh either. (01 §6)
2. Token refresh happens when half the JWT lifetime has passed, only from the prerun
   hook, `whoami`, and WebDAV paths. (01 §5)
3. SSO login stores the callback token and cannot obtain a decrypted Kyber key. (01 §2.1)
4. Legacy login uploads a freshly generated ed25519 PGP key pair on every login and
   sends Kyber as null. (01 §3)
5. In non-interactive mode, omitting an optional `--id`/`--destination` is an error;
   root needs an explicit empty value. (02 §1.5)
6. UUID validation accepts v1 to v8 plus nil and max, despite the "v4" error text. (02 §1.6)
7. `trash-list` is flat and account-wide; restore is a move defaulting to root;
   `delete-permanently-*` refuses items already in the trash. (02 §2.9-2.14)
8. Multipart starts strictly above 100 MiB, with 15 MiB parts and 10 concurrent PUTs,
   one cipher and one hash across all parts. (03 §3)
9. `upload-folder` skips 0-byte files and symlinks, never merges into an existing
   remote folder, exits 0 when individual files fail, and prints nothing for
   `--json` on success. (03 §5)
10. Downloads derive the key from the file's own bucket, never verify the hash, and
    reject bridge files with `version` 1 or missing. (03 §6)
11. `upload-file --overwrite` sends only `{fileId, size}`; names and timestamps are
    left unchanged. (03 §4)
12. Human-mode errors go to stdout; JSON errors are a single line
    `{success:false, message, command[, requestId][, code]}` with exit code 1, while
    "not logged in" style results exit 0. (01 §1.7)
13. WebDAV has no authentication unless `customAuth` is on, defaults to HTTPS on
    `127.0.0.1:3005`, trashes on DELETE, auto-creates missing parents, answers COPY
    with 501, and fakes LOCK. (04 §9)
14. WebDAV PUT needs `Content-Length`; a chunked upload without it creates an empty
    file (INFERRED). (04 §5.5)
