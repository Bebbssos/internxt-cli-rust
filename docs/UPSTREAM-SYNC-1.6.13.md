# Upstream sync plan: cli v1.6.7 → v1.6.13

> **Status (2026-12-15): done, except the leftovers listed below.**
>
> - **Core, in internxt-core 0.2.0** (Bebbssos/internxt-core-rust#23): items 1, 2 and 7,
>   plus the core half of 3.
> - **ixr:**
>   - item 3, CLI side: version-refusal message, JSON `code`, `upload-folder` stops early
>   - item 5: `upload-file --overwrite`
>   - the WebDAV table: PROPPATCH 207, OPTIONS, MOVE `Overwrite`, LOCK 201/200,
>     206 + `Content-Range`, stable ETags, 503/502 error mapping
>   - beyond upstream, from review:
>     - MOVE rejects the root, the source's own subtree and its ancestors
>       before replacing anything, and restores the replaced item if the move
>       fails
>     - `If-Range` is honoured
>   - housekeeping: new pins, workspaces notes
> - **Already true, no change needed:**
>   - item 6: downloads already use the file's own bucket
>   - item 8: ixr never had a v4-only UUID check; the API now issues UUIDv7
>   - from the WebDAV table:
>     - MKCOL on an existing folder already returns 405
>     - folder create already adopts a folder made by a racing request
>     - PUT already replaces the file in place
>     - an unread request body already closes the connection (hyper)
> - **Decided:** item 4, first kept workspaces as an ixr-only feature; later
>   reversed — workspaces are now removed from ixr and internxt-core (option (c)),
>   with `IXR_WORKSPACE_ID` rejected rather than ignored.
> - **Not done:**
>   - **Item 9, SSO bind:** dropped. Upstream still listens on all interfaces; only its
>     redirect is fixed to `127.0.0.1`. Binding loopback by default would break
>     `login-sso` behind a port forward (e.g. Docker). Hardening needs a separate
>     bind option, which is a decision of its own.
>   - **Prerun compatibility check:** `GET /clients/compatibility` answers 400
>     "Unknown client" for ixr's own identity, so there is nothing to check.
>   - **SSO `auth-link-error?reason=` redirect:** ixr redirects before the token
>     refresh that could fail.
>   - **Core `create_folder_with_retry`:** it still retries a version refusal a
>     few times before returning it.
>   - **The P2 list.**

Baseline (TODO.md): cli `d977ab5` v1.6.7, sdk v1.17.17, inxt-js v3.3.5, lib v1.5.1.
Upstream now (2026-12-15): cli `a1d4892` v1.6.13 (runs **sdk 1.29.4**), sdk HEAD 1.30.0,
inxt-js v3.3.6, lib v1.5.2. 195 cli commits, mostly dependency bumps.

- **inxt-js 3.3.5 → 3.3.6** only moves to Node 24 and bumps dependencies, so the
  network layer is unchanged.
- **lib 1.5.2** renames `validateJwtAndCheckExpiration` to `validateJwt`. The
  refresh threshold math is unchanged, so only a doc comment in core
  (`auth.rs:157`) needs editing.
- **Crypto** doesn't change.

---

## P0: server-side deprecations (do first)

### 1. Folder listing: offset → cursor (core)
Upstream schema marks `GET /folders/content/{uuid}/files` and `.../folders` as `@deprecated`.
The CLI switched to `getFolder{Files,Folders}ByUuidWithCursor` in `6a54770` / `bf51740`.

- **New endpoints:**
  - `GET /folders/v2/content/{uuid}/files`
  - `GET /folders/v2/content/{uuid}/folders`
- **Query:**
  - `limit` (50–1000; upstream uses 1000), `order=ASC` and `cursor`.
  - Opt-ins: `withThumbnails`, `withFavorites`, `withSharings`.
- **Response:**
  - `{ files | folders, nextCursor }`. Loop until `nextCursor` is null (upstream `PaginationUtils.fetchAllPages`).
  - It holds only EXISTS items, sorted by plainName. There is no `sort` param.
- **Core changes:**
  - Rewrite `get_folder_subfolders` / `get_folder_subfiles` (`api.rs:~1352-1397`) for the personal drive.
  - Workspaces have **no v2 endpoint**. Keep `/workspaces/{id}/folders/{uuid}/...?offset=` there (see item 4).
- **Thumbnails:** v2 `thumbnails[]` objects are camelCase (`bucketId`, `bucketFile`, `maxWidth`,
  `maxHeight`; `fileId` is deprecated and always 0). Add serde aliases on `ThumbnailMeta`
  (`models.rs:~268`), otherwise thumbnails silently come back empty. Request
  `withThumbnails=true` where the caller needs them (`thumbnail_ops.rs`, serve listing).
- **Callers:** they get far fewer round-trips (1000 per page instead of 50), and none of
  them need API changes if the core signatures stay the same.
  - core: `transfer.rs:462`
  - cli: `drive_ops.rs`, `paths.rs`, `sync.rs`, `serve/tree.rs`, `thumbnail_ops.rs`

### 2. Trash listing → `/files/sync` + `/folders/sync` (core)
Upstream `trash.service.ts` dropped `/storage/trash/paginated?offset=` for the sync endpoints.

- **Query:**
  - First page: `updatedAt=1970-01-01T00:00:00.000Z&status=TRASHED&limit=1000`.
  - Later pages: `cursor=…&status=TRASHED&limit=1000`.
- **Core changes:** replace the personal branch of trash listing (`api.rs:~1504-1507`).
  Clearing the trash (`DELETE /storage/trash/all`) stays as it is.
- **Also:** these endpoints are the basis for a cheap **delta sync** (P2).

### 3. Handle "client version unsupported" (core + cli)
The new backend gate (upstream `fdfe9f9`, `185d4ca`) returns an error body with
`errorCode: "CLIENT_VERSION_UNSUPPORTED"` and an optional `recommendedVersion`. Upstream:

- **Prerun hook:** calls `GET {DRIVE_NEW_API_URL}/clients/compatibility` with basic headers,
  times out after 2 s and caches the answer for 6 h. The status is one of
  `up_to_date | update_recommended | deprecated | unsupported`. Upstream's response:
  - `unsupported`: blocks every command except logout, logs, webdav-config and help.
  - `deprecated`: warns, including the `sunsetAt` date.
  - `update_recommended`: warns at most once an hour.
- **Error handling:**
  - Never clears credentials when a refresh fails with that code. Only clears them on
    401/403-style 4xx, not 408/429.
  - Fails folder/batch uploads fast instead of retrying.
  - Redirects the SSO callback to `/auth-link-error?reason=CLIENT_VERSION_UNSUPPORTED`.
  - Prints `code` in `--json` errors.
- **Probe result:** `internxt-cli` 1.6.7 and 1.6.13 both get `up_to_date`. Our identity
  **`internxt-cli-rust` 0.3.1 gets `400 Unknown client or invalid version`**, so the server
  has an allow-list of client names. Plain API calls still work today, but this is the lever
  Internxt would use to cut unknown clients off.
- **Plan:**
  - core `ApiError`: parse `errorCode` / `recommendedVersion`, add
    `is_client_version_unsupported()`.
  - core refresh (`auth.rs`): don't treat that error, 408, 429 or 5xx as "credentials
    invalid".
  - cli: print a clear message ("Internxt rejected this client version") and use
    `code: CLIENT_VERSION_UNSUPPORTED` in `--json`. Don't wipe the account. Upload retry
    loops and serve backends should abort instead of retrying.
  - cli prerun compatibility check: optional, and only meaningful if we present an identity
    the endpoint knows. Suggest an opt-in or skip it, with `IXR_SKIP_VERSION_CHECK`
    mirroring `INXT_SKIP_VERSION_CHECK`. **Decision needed.**

## P1: behaviour parity in commands

### 4. Workspaces removed upstream (decision)
Upstream `25e1541` (v1.6.9) removed the `workspaces-list/use/unset` commands, workspace
credential refresh, workspace routing in folder/trash/upload, `?workspaceid=` in links and
docker `INXT_WORKSPACE_ID`. The server API still exists, but the SDK is deprecating
`/workspaces/{id}/files|folders` and gives them no cursor replacement.

Options:
- (a) **Keep** as a beyond-upstream feature, on the old offset endpoints for workspace context.
  Document that it's no longer an upstream parity feature and may break.
- (b) **Deprecate** it: warn on `workspaces use` and `IXR_WORKSPACE_ID` now, remove later.
- (c) **Remove** it now to mirror upstream (cli `workspaces.rs`, core `api.rs` workspace branches,
  `x-internxt-workspace` header).

Recommendation: (a) now, revisit if the workspace offset endpoints start failing.

**Superseded:** (c) was chosen later — workspaces are removed from ixr and internxt-core.

### 5. `upload-file --overwrite` / `-o` (cli + core)
If a same-named file exists in the destination, upstream replaces it in place instead of creating a
duplicate:
1. Looks it up via `checkDuplicatedFiles`, which is `POST /folders/content/{uuid}/files/existence`.
   Core already has this at `api.rs:558`.
2. Replaces it with `PUT /files/{uuid}` `{fileId, size}`. Core already has `replace_file`
   at `api.rs:836`.
3. The message says "overwritten". Wire both into `upload-file`, and consider the same for
   `upload-folder`.

### 6. Download from the file's own bucket (cli)
Upstream now passes `driveFile.bucket` to `downloadToStream` (download-file, WebDAV GET) instead of
the user's bucket. Check ixr's download paths, including serve backends, and use
`DriveFileData.bucket` when it's present.

### 7. Folder metadata: drop `deleted`/`removed` (core)
Upstream `2cfd4b0` ("removing reliance on to-be-deprecated deleted/removed fields"):
- Status comes from `status` only.
- Names come from `plainName` only, with no fallback to the encrypted `name`.
- Times come from `creationTime`/`modificationTime`, not `creation_time`.

Make `is_live()` in core (`models.rs:~346`) prefer `status`, and keep the booleans only as a
fallback.

### 8. UUID validation (cli)
Upstream now accepts any valid UUID version (`uuid.validate`), not only v4. Any v4-only check in
ixr should be relaxed.

### 9. SSO `--host` removed upstream (cli, small)
Upstream dropped `login --host` / `INXT_LOGIN_SERVER_HOST`, so the redirect is always
`http://127.0.0.1:{port}/callback`. ixr still has `--host` and binds `0.0.0.0` (`sso.rs:49`).
- Keep `--host` as beyond upstream, but bind `127.0.0.1` unless `--host` is given. Binding all
  interfaces by default exposes the callback, which carries credentials, to the LAN.

## P1: WebDAV (`serve webdav`) parity fixes from upstream

| upstream change | ixr status | todo |
|---|---|---|
| PROPPATCH returns 207 Multi-Status with each prop `403 Forbidden` (`5c75adb`) | returns 501 (`webdav/mod.rs:311`) | implement the 207 response. macOS Finder and Windows send PROPPATCH after PUT |
| OPTIONS `Allow` lists PROPPATCH | no | add once implemented |
| MOVE honours `Overwrite: F` → 412. Overwrite → 204, new → 201 (`5096877`) | check `handlers.rs` MOVE | mirror |
| LOCK on a missing resource → 201, existing → 200 (`e450077`) | check | mirror |
| GET/HEAD range → 206 + `Content-Range`. Unsatisfiable → 416 + `bytes */size`. Malformed → 400 (`3287ed0`, `2025919`, `ae99e04`) | 416 exists (`handlers.rs:293`) | verify 206/Content-Range/HEAD |
| GET sends `ETag` | check | add |
| MKCOL on an existing folder → 405 | check | mirror |
| Folder auto-create reuses an existing folder on an "already exists" race (`371b874`) | `get_or_create_child` | verify it handles 409 |
| PUT over an existing file uses `replaceFile` (`PUT /files/{uuid}`), falling back to delete+create (`7b76911`) | already does replace (fixed in 0.3.1) | none |
| Failed lookups map to 503 + `Retry-After` on transient/5xx and 502 on upstream 401/403, not a false 404 (`a302021`, `562d78b`) | check error mapping in serve | mirror, so clients don't delete local copies on a transient error |
| Abort the connection on an incomplete request body (`383b170`) | check | mirror |

## P2: optional / nice-to-have

- **Delta sync:** use `/files/sync` + `/folders/sync` (cursor and `updatedAt`) in `ixr sync`
  and the serve cache instead of full tree walks.
- **`withThumbnails` / `withFavorites` / `withSharings`:** v2 listing extras, which could
  enrich `list --extended`.
- **`mail` usage:** `GET /users/usage` now has a `mail` field. Show it in `usage` / `whoami`
  if the total is broken down.
- **Dead code:**
  - legacy top-level `privateKey` fallback (`auth.rs:149`)
  - `Thumbnail.file_id` (`models.rs:292`)
  - lib-rename doc comment (`auth.rs:157`)
- **Path-lookup encoding:** upstream now URL-encodes `?path=` for `/files/meta` and `/folders/meta`
  through URLSearchParams. Double-check core's encoding there.
- **Update notice:** upstream added `plugin-warn-if-update-available`. ixr has `self_update_cmd.rs`
  and could add a cached "new version available" stderr notice.
- **Watch list (no change now):**
  - public share endpoints moved the code/password into the `x-share-code` and
    `x-share-password` headers. This only matters if shared-link download gets ported.
  - `PUT /auth/tfa` now needs `pass` (sdk 1.30.0). This only matters if 2FA enable is ported.

## Housekeeping (when done)

- Bump the pins in `TODO.md` and `scripts/fetch-upstream-sources.sh` to cli v1.6.13, sdk 1.29.4,
  inxt-js 3.3.6 and lib 1.5.2.
- Update CLAUDE.md: the `IXR_WORKSPACE_ID` note no longer "mirrors upstream's docker
  `INXT_WORKSPACE_ID`".
- Core release, then bump `internxt-core` in `Cargo.toml`.

## Suggested order

1. Core PR: items 1, 2, 3 (ApiError + refresh), 7, plus `ThumbnailMeta` aliases. Release
   0.1.9.
2. CLI PR: bump core, plus items 3 (cli side), 5, 6, 8, 9.
3. CLI PR: the WebDAV parity table.
4. Workspace decision (item 4), then housekeeping.
