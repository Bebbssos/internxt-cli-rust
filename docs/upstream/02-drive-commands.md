# Official Internxt CLI — drive-management commands (metadata ops)

Scope: `list`, `create-folder`, `move-file`, `move-folder`, `rename-file`, `rename-folder`,
`trash-file`, `trash-folder`, `trash-list`, `trash-clear`, `trash-restore-file`,
`trash-restore-folder`, `delete-permanently-file`, `delete-permanently-folder`.
Not covered: file content transfer, WebDAV, login.

All citations are paths relative to `upstream/`. Everything here was read from code, not READMEs.

## 0. Versions

Versions: `@internxt/cli` 1.6.13 with `@internxt/sdk` 1.29.1, `@internxt/inxt-js` 3.3.6 and `@internxt/lib` 1.5.2. See [README.md](README.md#versions-this-describes).

Other libraries: `@oclif/core` 5.1.12, `uuid` 14.0.3, `tty-table` 7.2.2, `dayjs` 1.11.23.

---

## 1. Shared plumbing (applies to every command in this document)

### 1.1 Base URL, clients, headers

- Config comes from `cli/.env`, loaded by `cli/bin/run.js:3` (dotenv) and read through
  `ConfigService.get` = `process.env[key]` (`cli/src/services/config.service.ts:32-36`), so every value is
  env-overridable:
  - `DRIVE_NEW_API_URL=https://gateway.internxt.com/drive` (`cli/.env:2`)
  - `DRIVE_WEB_URL=https://drive.internxt.com` (`cli/.env:1`)
  - `DESKTOP_HEADER` (`cli/.env:7`; value not reproduced here)
- Two SDK clients are used by this document, both built on the same base URL `DRIVE_NEW_API_URL`:
  - `SdkManager.getStorage()` → `Drive.Storage.client(DRIVE_NEW_API_URL, appDetails, apiSecurity)`
    (`cli/src/services/sdk-manager.service.ts:87-94`) — used for everything except clear-trash.
  - `SdkManager.getTrash()` → `Trash.client(DRIVE_NEW_API_URL, appDetails, apiSecurity)`
    (`sdk-manager.service.ts:97-104`) — used only for `clearTrash`.
  - Both throw `Error('Api security properties not found in SdkManager')` if `SdkManager.init` was never
    called (`sdk-manager.service.ts:47-52`).
- `appDetails` (`sdk-manager.service.ts:58-64`): `clientName` = `package.json` `clientName` = `internxt-cli`
  (`cli/package.json:27`), `clientVersion` = `package.json` version (`1.6.13`), `desktopHeader` = `DESKTOP_HEADER`.
- `apiSecurity` = `{ token, retryOptions: { maxRetries: 3 } }` (`sdk-manager.service.ts:10,24-32`). No
  `workspaceToken`, no `unauthorizedCallback` (SDK defaults it to a no-op, `sdk/src/shared/http/client.ts:55-57`).
- Request headers on every call (`sdk/src/drive/storage/index.ts:756-775`, `sdk/src/drive/trash/index.ts:141-150`,
  `sdk/src/shared/headers/index.ts:25-42,74-101`):

  | Header | Value |
  |---|---|
  | `content-type` | `application/json; charset=utf-8` |
  | `internxt-version` | `1.6.13` |
  | `internxt-client` | `internxt-cli` |
  | `x-internxt-desktop-header` | value of `DESKTOP_HEADER` (only if non-empty) |
  | `Authorization` | `Bearer <token>` (the user's `newToken` JWT from the credentials file) |

  No `x-internxt-workspace` header is ever sent (no workspaceToken in apiSecurity). No
  `internxt-resources-token` (the CLI never passes `resourcesToken`).
- HTTP client: axios instance with `baseURL`; response interceptor returns `response.data` directly
  (`sdk/src/shared/http/client.ts:310-321`). `DELETE` sends its optional body as axios `data`
  (`client.ts:302-304`); GET query objects are passed as axios `params` (`client.ts:155-173`), so
  `undefined` values are dropped from the query string by axios.
- Some SDK paths have no leading slash (`folders/${uuid}/meta`, `sdk/src/drive/storage/index.ts:825`);
  axios joins them to baseURL, so the effective URL is still `{DRIVE_NEW_API_URL}/folders/{uuid}/meta`.

### 1.2 Retry behaviour (important quirk)

- `HttpClient.execute` wraps every call in `retryWithBackoff(fn, {maxRetries: 3})`
  (`sdk/src/shared/http/client.ts:86-92`).
- `retryWithBackoff` (`sdk/src/shared/http/retryWithBackoff.ts:53-86`) only retries when
  `error.status === 429` AND `error.headers['retry-after']` parses as an integer (seconds); delay =
  `min(retryAfter*1000, 70000)` ms; up to 3 attempts total, then rethrows with message prefixed
  `Max retries exceeded: `.
- BUT errors are normalized to `AxiosResponseError` *before* reaching `retryWithBackoff`, and that class
  has only `request`, `data`, `status`, `xRequestId` — **no `headers` property**
  (`sdk/src/shared/types/errors.ts` `AxiosResponseError`; same in 1.29.1 dist). So
  `extractRetryAfter` returns `undefined` and the 429 is rethrown immediately. **Net effect as read from
  code: no retry ever happens for these commands**, on any status. (UNVERIFIED at runtime, but the code
  path is unambiguous.)
- There is no CLI-level retry in any command in this document.

### 1.3 Pre-run hooks (run before every command here)

Declared in `cli/package.json:120-125`, order: `version_check` then `auth_check`.

1. `version_check` (`cli/src/hooks/prerun/version_check.ts`): `ClientCompatibilityService.evaluate()` —
   may block with `ClientVersionUnsupportedError` (exit 1) or print a warning to stderr. Uses a 6h cache
   file and a 2s request timeout (`cli/src/services/client-compatibility.service.ts:33-35`); skippable via
   `INXT_SKIP_VERSION_CHECK`. Details: [01-auth-session-crypto.md](01-auth-session-crypto.md) §5.2.
2. `auth_check` (`cli/src/hooks/prerun/auth_check.ts:20-51`): for all commands except
   whoami/login/login-legacy/logout/logs/webdav/webdav-config/autocomplete it prints spinner
   `Checking credentials` (suppressed if argv contains `--json`), calls
   `AuthService.getAuthDetails()` (reads + validates credentials, refreshes the token if needed, calls
   `SdkManager.init({token})`), clears the spinner line, then `DatabaseService.instance.initialize()`.
   On failure → `CLIUtils.catchError` + `exit(1)`.

So each command's own `ConfigService.readUser()` + `MissingCredentialsError` check is effectively a
second guard; the hook already failed earlier if credentials are missing/expired.

### 1.4 Common flags (`cli/src/utils/cli.utils.ts:87-103`)

| Flag | Char | Env fallback | Type | Meaning |
|---|---|---|---|---|
| `--non-interactive` | `-x` | `INXT_NONINTERACTIVE` | boolean | Never prompt; throw instead. helpGroup `helper`. |
| `--debug` | – | `INXT_DEBUG` | boolean | On error (non-json), also log the error + stack via winston (`ErrorUtils.report`). helpGroup `helper`. |
| `--json` | – | (oclif `enableJsonFlag = true` on every command) | boolean | See 1.7. |

No command in this document has positional args (`static readonly args = {}` everywhere). None of the
command-specific flags has an env fallback or a default value.

### 1.5 `getValueFromFlag` — flag → validation → prompt (`cli/src/utils/cli.utils.ts:105-143`, `178-212`)

```
if flag.value is truthy:
    if canBeEmpty && flag.value.trim() == ""  -> return ""
    if validate(flag.value)                    -> return flag.value
    else if nonInteractive                     -> throw validation.error
    else                                       -> print "⚠ Error: <validation.error.message>" (red) and fall through to prompt
if nonInteractive -> throw NoFlagProvidedError("No <flagName> flag has been provided")
else prompt up to maxAttempts (default 3):
    value = inquirer input(message)
    if canBeEmpty and value is empty/whitespace -> return ""
    if valid -> return value
    else attempts++; if attempts < max: print "⚠ Warning: <error.message>, please type it again" (colour #a67805)
after 3 invalid answers -> throw validation.error
```

- Prompts use `@inquirer/prompts` `input({message})` (`cli/src/utils/inquirer.utils.ts:24-27`).
- The returned value is **not trimmed** (a name with leading/trailing spaces is sent as typed).
- `CLIUtils.parseEmpty` (`cli.utils.ts:310`): `input.trim().length === 0 ? ' ' : input`. It is the oclif
  `parse` hook on the "optional folder id" flags (`list --id`, `create-folder --id`, and `--destination`
  of move/restore). Purpose: `--id ""` becomes `' '` (truthy) so `getValueFromFlag` treats it as
  "explicitly empty" and returns `''` (→ root folder) instead of prompting / throwing.
- **Quirk:** in `--non-interactive` mode, *omitting* an optional-looking flag (`list` without `--id`,
  `move-file` without `--destination`, …) throws `No id flag has been provided` /
  `No destination flag has been provided`. To target the root folder non-interactively you must pass
  the flag with an empty value (`--id ""` / `--destination ""`). (That oclif actually invokes `parse` for an
  empty-string value is UNVERIFIED at runtime; it is clearly the intent of `parseEmpty`.)

### 1.6 Validation rules (`cli/src/services/validation.service.ts`)

- `validateUUID` (`:21-23`) = `uuid` package `validate()`. With uuid 14.0.3 the regex is
  `/^(?:[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/i`
  — i.e. **any UUID version 1-8 (RFC variant), plus nil and max UUID**, case-insensitive. The error text
  claims "v4" but v4 is not enforced.
- `validateStringIsNotEmpty` (`:33-35`) = `str.trim().length > 0`. That is the *only* name rule — no
  check for `/`, length, reserved characters, etc.
- Error messages (`cli/src/types/command.types.ts`):
  - `NotValidFolderUuidError`: `Folder UUID is not valid (it must be a valid v4 UUID)` (`:68-74`)
  - `NotValidFileUuidError`: `File UUID is not valid (it must be a valid v4 UUID)` (`:76-82`)
  - `EmptyFileNameError`: `File name can not be empty` (`:116-122`)
  - `EmptyFolderNameError`: `Folder name can not be empty` (`:124-130`)
  - `MissingCredentialsError`: `Missing credentials, please login first` (`:92-98`)
  - `NoFlagProvidedError`: `No ${flag} flag has been provided` (`cli/src/utils/cli.utils.ts:357-363`)

### 1.7 Output conventions

Human mode:
- Success: `this.log(green("✓ <message>"))` (`cli.utils.ts:35-37`).
- Error: `this.log(red("⚠ Error: <message>"))` (`cli.utils.ts:31-33`) — note errors go through
  `this.log`, i.e. **stdout**, not stderr.
- Tables: `tty-table` default rendering, `Table(header, rows).render()` (`cli.utils.ts:75-78`).

`--json` mode (oclif 5.1.12, `node_modules/@oclif/core/lib/command.js:192-193,251-259`):
- `this.log` is a no-op → no table, no success line, no spinner (`CLIUtils.doing/done` check `jsonFlag`).
- The object **returned by `run()`** is printed to stdout with `ux.colorizeJson(json, {pretty: true})`,
  i.e. pretty-printed (2-space) JSON. The shapes are given per command below.
- Errors: every command overrides `catch` to call `CLIUtils.catchError(...)` then `this.exit(1)`.
  In json mode `catchError` prints a **single-line** `JSON.stringify` via `console.log`
  (`cli.utils.ts:265-308`):
  ```json
  {"success":false,"message":"<msg>","command":"<command id>","requestId":"<if any>","code":"CLIENT_VERSION_UNSUPPORTED (only for that case)"}
  ```
  Exit code 1.

Error message construction (`cli.utils.ts:250-263`, `cli/src/utils/errors.utils.ts:45-60,84-89`):
- `message` = `error.message` (for HTTP failures this is axios' text, e.g. `Request failed with status code 404`)
  + `" [" + apiMessage + "]"` where `apiMessage` = response body `message` (string, or array joined with `, `).
- `requestId` = first non-empty string of `error.requestId`, `error.xRequestId` (response header
  `x-request-id`), `error.data.requestId`.
- Human mode appends ` (requestId: <id>)` to the message; JSON mode puts it in a separate `requestId` field
  and does NOT append it to `message`.
- If response body `errorCode === 'CLIENT_VERSION_UNSUPPORTED'`, the message is replaced by the
  ClientVersionUnsupportedError text and JSON gets `code`.

### 1.8 Root folder resolution

`CLIUtils.fallbackToRootFolderIdIfEmpty(folderId)` (`cli.utils.ts:331-337`): if the id is empty/whitespace →
`AuthService.getCurrentRootFolder()` (`cli/src/services/auth.service.ts:206-212`), which reads the stored
credentials and returns `loginCreds.user.rootFolderId` (throws `MissingCredentialsError` if no token or no
mnemonic). **No API call** — the root folder UUID is whatever was saved at login in the encrypted
credentials file (`~/.internxt-cli/.inxtcli`, `cli/src/constants/configs.ts:4,6`). `rootFolderId` is a
UUID string in the CLI's `LoginUserDetails` type (`cli/src/types/command.types.ts:10`).

### 1.9 Names, extensions, encryption of metadata

- **There is no client-side name encryption or decryption anywhere in this document.** A grep of `cli/src`
  (excluding webdav) for `plain_name|encrypt_version|encryptVersion|decryptName|encryptName` finds only
  `encryptVersion: EncryptionVersion.Aes03` in the *file upload / thumbnail* entry payloads
  (`cli/src/commands/upload-file.ts:131`, `cli/src/services/network/upload/upload-file.service.ts:120`,
  `cli/src/services/thumbnail.service.ts:56`) — nothing in list/create/rename/move/trash.
- Requests send only `plainName` (and `type` for files). The server's (encrypted) `name` and
  `encryptVersion` response fields are ignored for display; they are only passed through verbatim in `--json`.
- Display name for a file = `plainName + "." + type` when `type` is a non-empty string, else `plainName`
  (`cli/src/commands/list.ts:57`, `cli/src/commands/trash-list.ts:46`). Folders display `plainName`.
- A file's name is stored split: `plainName` (without extension) and `type` (extension without dot).

---

## 2. Commands

Legend for flows: every `run()` starts with `parse`, then
`ConfigService.readUser()` → throw `MissingCredentialsError` if undefined.

### 2.1 `list`

Source: `cli/src/commands/list.ts`.

- Aliases: **none** (`:13`). Description: `Lists the content of a folder id.`
- Flags: common +
  - `--id` / `-i` (string, optional, `parse: parseEmpty`) — "The folder id to list. Leave empty for the root folder."
  - `--extended` / `-e` (boolean, optional) — adds Created/Modified/Size columns.
- Prompt when `--id` missing (interactive): `What is the folder id you want to list? (leave empty for the root folder)`;
  empty answer → root. Validation: `validateUUID`, error `NotValidFolderUuidError`, `canBeEmpty: true` (`:94-115`).
- Flow (`:31-80`):
  1. Resolve folder uuid (flag/prompt) → `fallbackToRootFolderIdIfEmpty`.
  2. `DriveFolderService.getFolderContent(folderUuid)` → runs **in parallel** (`Promise.all`)
     `getFolderSubfolders` and `getFolderSubfiles` (`cli/src/services/drive/drive-folder.service.ts:40-72`).
  3. Build rows: all folders first, then all files (server order within each group).
  4. Print table; return JSON object.
- HTTP calls (each paginated, see §3):
  - `GET {DRIVE}/folders/v2/content/{folderUuid}/folders?limit=1000&order=ASC[&cursor=<nextCursor>]`
    (`sdk/src/drive/storage/index.ts:412-423`). Response `{ folders: FolderDto[], nextCursor: string|null }`.
  - `GET {DRIVE}/folders/v2/content/{folderUuid}/files?limit=1000&order=ASC[&cursor=<nextCursor>]`
    (`sdk/src/drive/storage/index.ts:391-402`). Response `{ files: FileDto[], nextCursor: string|null }`.
  - Why: cursor-based listing of existing children (SDK doc comment: "sorted by plain name", "Only existing
    files/folders are returned", page size 50-1000). The CLI sends no `withFavorites`/`withThumbnails`/`withSharings`.
  - There is **no** call to verify the folder exists / fetch its metadata first.
- Response fields used for display: folders `plainName`, `uuid`, `creationTime ?? createdAt`,
  `modificationTime ?? updatedAt`; files `plainName`, `type`, `uuid`, `size` (string → `Number()`),
  `creationTime ?? createdAt`, `modificationTime ?? updatedAt`.
- Human output: tty-table with headers `Type | Name | Id`, plus `Created | Modified | Size` when `--extended`
  (`:65-77`). Row values:
  - `type`: `folder` / `file`
  - `size`: `-` for folders; `FormatUtils.humanFileSize` for files — 1024-based, units
    `B KB MB GB TB PB EB ZB YB`, `Number(x.toFixed(2)) + ' ' + unit` (so `1 KB`, `1.5 MB`, `0 B`)
    (`cli/src/utils/format.utils.ts:7-11`).
  - dates: `dayjs(date).format('D MMMM, YYYY [at] HH:mm')` in **local time**, or `-` if invalid
    (`format.utils.ts:13-16`). Example: `5 March, 2025 at 14:07`.
  - An empty folder still prints the (header-only) table.
- `--json` shape (`:79`): `{ "success": true, "list": { "folders": [<raw FolderDto>...], "files": [<raw FileDto>...] } }`
  — the **raw API objects**, unmodified (not the display rows).
  - `FolderDto` fields (`sdk/src/schema.ts`): `type, id, parentId, parentUuid, name, parent, bucket, userId,
    encryptVersion, createdAt, updatedAt, uuid, plainName, size, creationTime, modificationTime, status,
    removed, deleted, isFavorite?`.
  - `FileDto` fields: `id, uuid, fileId, name, type, size (string), bucket, folderId, folderUuid,
    encryptVersion, userId, creationTime, modificationTime, createdAt, updatedAt, plainName, status,
    isFavorite?, thumbnails?, sharings?`.

### 2.2 `create-folder`

Source: `cli/src/commands/create-folder.ts`.

- Alias: `create:folder` (`:12`). Description: `Create a folder in your Internxt Drive`.
- Flags: common +
  - `--name` / `-n` (string, optional) — "The new name for the folder".
  - `--id` / `-i` (string, optional, `parse: parseEmpty`) — parent folder id; root if empty.
- Prompts: name → `What would you like to name the new folder?` (validate non-empty, `EmptyFolderNameError`);
  parent → `What is the ID of the folder where you would like to create the new folder? (leave empty for the root folder)`
  (validateUUID, `NotValidFolderUuidError`, canBeEmpty).
- Flow (`:31-65`):
  1. Get name, then parent uuid (→ root fallback).
  2. Spinner `Creating folder...` (not in json).
  3. `DriveFolderService.createFolder({ plainName: folderName, parentFolderUuid: folderUuid })` →
     `storageClient.createFolderByUuid` returns `[promise, requestCanceler]` (request already in flight).
  4. Registers `process.on('SIGINT')` → `requestCanceler.cancel('SIGINT received'); process.exit(1)`.
  5. Await the response, then **`await AsyncUtils.sleep(500)`** (comment: "This aims to prevent this issue:
     https://inxt.atlassian.net/browse/PB-1446").
  6. Spinner stop `done ✓`; print success.
- HTTP: `POST {DRIVE}/folders` body `{"plainName": "<name>", "parentFolderUuid": "<uuid>"}`
  (`sdk/src/drive/storage/index.ts:103-114`). No encrypted name, no `name` field, no timestamps sent.
  Response type `CreateFolderResponse` (`sdk/src/drive/storage/types.ts:279-297`): `id, parentId, parentUuid,
  name, bucket, userId, encryptVersion, deleted, deletedAt, createdAt, updatedAt, uuid, plainName, removed,
  removedAt, creationTime, modificationTime`. Fields used: `plainName`, `uuid`.
- **No duplicate pre-check, no retry, no conflict handling**: a name collision is whatever the server
  returns (surfaced as `Request failed with status code 409 [<server message>]`; exact status/message
  UNVERIFIED). (`DriveFolderService.findExistentFolder` / `POST /folders/content/{uuid}/folders/existence`
  exists in the service — `drive-folder.service.ts:98-112` — but this command does not use it.)
- Human output: `✓ Folder <plainName> created successfully, view it at <DRIVE_WEB_URL>/folder/<uuid>`
  (e.g. `https://drive.internxt.com/folder/<uuid>`), where `<plainName>` is the server-returned one.
- `--json`: `{ "success": true, "message": "<same text>", "folder": <raw CreateFolderResponse> }`.

### 2.3 `move-file`

Source: `cli/src/commands/move-file.ts`.

- Alias: `move:file`. Description: `Move a file into a destination folder.`
- Flags: common + `--id`/`-i` (string, optional; file id) + `--destination`/`-d` (string, optional,
  `parse: parseEmpty`; root if empty).
- Prompts: `What is the file id you want to move?` (validateUUID, `NotValidFileUuidError`, not emptiable);
  destination via `CLIUtils.getDestinationFolderUuid`: `What is the destination folder id? (leave empty for the root folder)`
  (validateUUID, `NotValidFolderUuidError`, canBeEmpty) (`cli.utils.ts:145-176`).
- Flow: file uuid → destination (→ root fallback) → `DriveFileService.moveFile(fileUuid, {destinationFolder})`.
- HTTP: `PATCH {DRIVE}/files/{fileUuid}` body `{"destinationFolder": "<folderUuid>"}`
  (`sdk/src/drive/storage/index.ts:631-633`; `MoveFileDto` also allows optional `name`, `type` — the CLI
  never sends them). Response: `FileMeta`, returned untouched.
- No pre-fetch of the file or destination; no check that source ≠ destination.
- Human: `✓ File moved successfully to: <destinationFolderUuid>`.
- `--json`: `{ "success": true, "message": "File moved successfully to: <uuid>", "file": <raw PATCH response> }`.

### 2.4 `move-folder`

Source: `cli/src/commands/move-folder.ts`.

- Alias: `move:folder`. Description: `Move a folder into a destination folder.`
- Flags: common + `--id`/`-i` (folder id) + `--destination`/`-d` (`parseEmpty`; root if empty).
- Prompts: `What is the folder id you want to move?` (validateUUID, `NotValidFolderUuidError`);
  destination prompt as in 2.3.
- HTTP: `PATCH {DRIVE}/folders/{folderUuid}` body `{"destinationFolder": "<folderUuid>"}`
  (`sdk/src/drive/storage/index.ts:136-138`; `MoveFolderDto` also allows optional `name` — not sent).
  Response: `FolderMeta`, returned untouched.
- Human: `✓ Folder moved successfully to: <destinationFolderUuid>`.
- `--json`: `{ "success": true, "message": "Folder moved successfully to: <uuid>", "folder": <raw PATCH response> }`.

### 2.5 `rename-file`

Source: `cli/src/commands/rename-file.ts`.

- Alias: `rename:file`. Description: `Rename a file.`
- Flags: common + `--id`/`-i` (file id) + `--name`/`-n` (new name). Both optional strings.
- Prompts: `What is the file id you want to rename?` (validateUUID, `NotValidFileUuidError`);
  `What is the new name of the file?` (non-empty, `EmptyFileNameError`).
- Name splitting (`:39-41`): `path.parse(fileName)` → `newName = pathInfo.name`,
  `newType = pathInfo.ext.replace('.', '')` (removes the first dot only).
  - `report.pdf` → plainName `report`, type `pdf`
  - `archive.tar.gz` → plainName `archive.tar`, type `gz`
  - `README` → plainName `README`, type `""` (empty string **is sent**, not null/omitted)
  - `.gitignore` → plainName `.gitignore`, type `""` (node treats a leading-dot name as having no ext)
  - `a/b.txt` → plainName `b`, type `txt` — **the directory part is silently dropped** (path.parse on POSIX;
    on Windows `\` is also a separator).
  - `name.` → plainName `name`, type `""` (ext is `.`).
- HTTP: `PUT {DRIVE}/files/{fileUuid}/meta` body `{"plainName": "<newName>", "type": "<newType>"}`
  (`sdk/src/drive/storage/index.ts:587-597`). Response ignored.
- Human: `✓ File renamed successfully with: <newName>[.<newType>]`.
- `--json`: `{ "success": true, "message": "...", "file": { "uuid": "<fileUuid>", "plainName": "<newName>", "type": "<newType>" } }`
  — locally constructed, not the server response.

### 2.6 `rename-folder`

Source: `cli/src/commands/rename-folder.ts`.

- Alias: `rename:folder`. Description: `Rename a folder.`
- Flags: common + `--id`/`-i` (folder id) + `--name`/`-n` (new name).
- Prompts: `What is the folder id you want to rename?` (validateUUID, `NotValidFolderUuidError`);
  `What is the new name of the folder?` (non-empty, `EmptyFolderNameError`).
- HTTP: `PUT {DRIVE}/folders/{folderUuid}/meta` body `{"plainName": "<name>"}`
  (`sdk/src/drive/storage/index.ts:163-175`). Response ignored. Name sent verbatim (no path parsing, no trim).
- Human: `✓ Folder renamed successfully with: <name>`.
- `--json`: `{ "success": true, "message": "...", "folder": { "uuid": "<folderUuid>", "plainName": "<name>" } }`.

### 2.7 `trash-file`

Source: `cli/src/commands/trash-file.ts`.

- Alias: `trash:file`. Description: `Moves a given file to the trash.`
- Flags: common + `--id`/`-i` (file id).
- Prompt: `What is the file id you want to trash?` (validateUUID, `NotValidFileUuidError`).
- HTTP: `POST {DRIVE}/storage/trash/add` body `{"items": [{"uuid": "<fileUuid>", "type": "file"}]}`
  (`cli/src/services/drive/trash.service.ts:18-21`, `sdk/src/drive/storage/index.ts:667-675`). Uses the
  **Storage** client's `addItemsToTrash` (the Trash client has an identical method, unused). No `id`
  field (deprecated numeric id). Response ignored (200, no content per schema).
- No pre-fetch of the file.
- Human: `✓ File trashed successfully.`
- `--json`: `{ "success": true, "message": "File trashed successfully.", "file": { "uuid": "<uuid>" } }`.

### 2.8 `trash-folder`

Source: `cli/src/commands/trash-folder.ts`. Same as 2.7 with:
- Alias `trash:folder`; description `Moves a given folder to the trash.`
- Prompt `What is the folder id you want to trash?` (`NotValidFolderUuidError`).
- Body `{"items": [{"uuid": "<folderUuid>", "type": "folder"}]}`.
- Human `✓ Folder trashed successfully.`; JSON `{ "success": true, "message": "Folder trashed successfully.", "folder": { "uuid": "<uuid>" } }`.

### 2.9 `trash-list`

Source: `cli/src/commands/trash-list.ts`, `cli/src/services/drive/trash.service.ts:46-72`.

- Alias: `trash:list`. Description: `Lists the content of the trash.`
- Flags: common + `--extended`/`-e` (boolean). No id flag, no prompts (so `--non-interactive` is irrelevant).
- Flow: `TrashService.getTrashFolderContent()` → in parallel `getTrashedFolders()` + `getTrashedFiles()`.
- HTTP (each paginated, §3) — **the "sync/delta" endpoints filtered by status, not a dedicated trash endpoint**:
  - `GET {DRIVE}/folders/sync?updatedAt=1970-01-01T00:00:00.000Z&status=TRASHED&limit=1000` (first page),
    then `GET {DRIVE}/folders/sync?cursor=<nextCursor>&status=TRASHED&limit=1000`
    (`sdk/src/drive/storage/index.ts:449-457`). Response `{ folders: FolderSyncDto[], nextCursor: string|null }`.
  - `GET {DRIVE}/files/sync?updatedAt=1970-01-01T00:00:00.000Z&status=TRASHED&limit=1000`, then
    `...?cursor=<nextCursor>&status=TRASHED&limit=1000` (`sdk/src/drive/storage/index.ts:432-440`).
    Response `{ files: FileSyncDto[], nextCursor: string|null }`.
  - `SCAN_FROM = new Date(0).toISOString()` = `1970-01-01T00:00:00.000Z` (`trash.service.ts:16`).
    `updatedAt` is sent only on the first request; `cursor` replaces it afterwards (`trash.service.ts:69-72`).
    Query-string key order follows object order: position (`updatedAt`|`cursor`), `status`, `limit`.
  - Why: enumerate every item of the account with status `TRASHED`. Consequence: the result is a **flat
    list of all trashed items account-wide** — including items that sit *inside* a trashed folder if the
    server marks them TRASHED individually (server behaviour UNVERIFIED) — not a "trash root" view.
    SDK doc comment says root folders are excluded from `/folders/sync`.
  - The old offset endpoint `GET /storage/trash/paginated` (`sdk/src/drive/trash/index.ts:49-92`) is **not** used.
- Display/table identical to `list` (same row mapping, same headers, same `--extended` columns)
  (`trash-list.ts:32-66`). Sort order = server order of the sync endpoint (by updatedAt/cursor — UNVERIFIED),
  folders first then files.
- `--json`: `{ "success": true, "list": { "folders": [<raw FolderSyncDto>...], "files": [<raw FileSyncDto>...] } }`.
  - `FolderSyncDto`: `type, id, parentId, parentUuid, name, parent, bucket, userId, encryptVersion, createdAt,
    updatedAt, uuid, plainName, size, creationTime, modificationTime, status, removed, deleted`.
  - `FileSyncDto`: `id, uuid, fileId, name, type, size (string), bucket, folderId, folderUuid, encryptVersion,
    userId, creationTime, modificationTime, createdAt, updatedAt, plainName, status, sharings?`.

### 2.10 `trash-clear`

Source: `cli/src/commands/trash-clear.ts`.

- Alias: `trash:clear`. Description: `Deletes permanently all the content of the trash. This action cannot be undone.`
- Flags: common + `--force`/`-f` (boolean) — "It forces the trash to be emptied without confirmation."
- Flow (`:23-49`):
  - If `--force` → go straight to the API call.
  - Else if `--non-interactive` → print `⚠ Error: The "non interactive" flag is enabled, but the "force" flag has not been provided. User confirmation is required to empty the trash permanently.`
    and **return** `{ success: false, message }` (no throw).
  - Else prompt (inquirer `confirm`, default `false`):
    `Empty trash? All items in the Drive Trash will be permanently deleted. This action cannot be undone.`
    `InquirerUtils` maps the boolean to `'y'`/`'n'` (`cli/src/utils/inquirer.utils.ts:13-16`); the command
    lowercases/trims and takes the first char; anything other than `y` → print
    `⚠ Error: User confirmation is required to empty the trash permanently.` and return `{ success: false, message }`.
- HTTP: `DELETE {DRIVE}/storage/trash/all` — no body, no query (`sdk/src/drive/trash/index.ts:111-113`,
  via the **Trash** client). Response ignored.
- Human: `✓ Trash emptied successfully.`
- `--json`: `{ "success": true, "message": "Trash emptied successfully." }`; refusal paths:
  `{ "success": false, "message": "<one of the two messages above>" }`.
- **Quirk:** the two refusal paths return normally → **exit code 0** with `success:false` (in json mode the
  object is printed pretty by oclif, unlike thrown errors which print single-line and exit 1).

### 2.11 `trash-restore-file`

Source: `cli/src/commands/trash-restore-file.ts`.

- Alias: `trash:restore:file`. Description: `Restore a trashed file into a destination folder.`
- Flags: common + `--id`/`-i` (file id) + `--destination`/`-d` (`parseEmpty`; "Leave empty for the root folder").
- Prompts: `What is the file id you want to restore?` (validateUUID, `NotValidFileUuidError`); destination
  prompt as in 2.3.
- **Restore == move.** Exactly the same call as `move-file`:
  `PATCH {DRIVE}/files/{fileUuid}` body `{"destinationFolder": "<destUuid>"}` (`:47`).
  - Default destination is the **user's root folder** (from stored credentials), *not* the item's original
    parent. The CLI never looks up where the item was before trashing.
  - No check that the file is actually trashed (so this works as a plain move for a non-trashed file);
    that the server flips status TRASHED→EXISTS on move is server behaviour (UNVERIFIED from CLI code).
- Human: `✓ File restored successfully to: <destinationFolderUuid>`.
- `--json`: `{ "success": true, "message": "File restored successfully to: <uuid>", "file": <raw PATCH response> }`.

### 2.12 `trash-restore-folder`

Source: `cli/src/commands/trash-restore-folder.ts`. Same as 2.11 with:
- Alias `trash:restore:folder`; description `Restore a trashed folder into a destination folder.`
- Prompt `What is the folder id you want to restore?` (`NotValidFolderUuidError`).
- HTTP `PATCH {DRIVE}/folders/{folderUuid}` body `{"destinationFolder": "<destUuid>"}` (`:47-49`).
- Human `✓ Folder restored successfully to: <uuid>`; JSON `{ "success": true, "message": "...", "folder": <raw PATCH response> }`.

### 2.13 `delete-permanently-file`

Source: `cli/src/commands/delete-permanently-file.ts`.

- Alias: `delete:permanently:file`. Description: `Deletes permanently a file. This action cannot be undone.`
- Flags: common + `--id`/`-i` (file id). **No `--force`, no confirmation prompt.**
- Prompt: `What is the file id you want to permanently delete? (This action cannot be undone)`
  (validateUUID, `NotValidFileUuidError`).
- Flow (`:24-42`):
  1. `DriveFileService.getFileMetadata(fileUuid)` → `GET {DRIVE}/files/{fileUuid}/meta`
     (`sdk/src/drive/storage/index.ts:240-251`), mapped by `DriveUtils.driveFileMetaToItem`
     (`cli/src/utils/drive.utils.ts:25-42`):
     - missing `uuid` in response → `ServiceUnavailableError('Unusable file metadata received from the API')`;
     - `status !== 'EXISTS'` → `NotFoundError('File with uuid <uuid> not found')`
       (`cli/src/services/drive/drive-file.service.ts:96-107`).
     Why: existence check + obtain the canonical uuid.
  2. `TrashService.deleteFile(driveFile.uuid)` → `DELETE {DRIVE}/files/{uuid}` — no body
     (`sdk/src/drive/storage/index.ts:605-607`); typed response `{ deleted: boolean }`, ignored.
- **Quirk:** because of the `status === EXISTS` gate, **a file that is already in the trash cannot be
  permanently deleted with this command** (it fails with "File with uuid … not found"). It deletes only
  live (non-trashed) files directly, bypassing the trash. The `if (!driveFile) throw new Error('File not found')`
  branch (`:34-36`) is effectively dead code.
- Human: `✓ File permanently deleted successfully` (no trailing period).
- `--json`: `{ "success": true, "message": "File permanently deleted successfully" }` (no file object).

### 2.14 `delete-permanently-folder`

Source: `cli/src/commands/delete-permanently-folder.ts`.

- Alias: `delete:permanently:folder`. Description: `Deletes permanently a folder. This action cannot be undone.`
- Flags: common + `--id`/`-i` (folder id). No force/confirmation.
- Prompt: `What is the folder id you want to permanently delete? (This action cannot be undone)`
  (validateUUID, `NotValidFolderUuidError`).
- Flow (`:24-42`):
  1. `DriveFolderService.getFolderMetaByUuid(folderUuid)` → `GET {DRIVE}/folders/{folderUuid}/meta`
     (`sdk/src/drive/storage/index.ts:813-828`; response `FolderDto`), mapped by
     `DriveUtils.driveFolderMetaToItem`; missing uuid → `ServiceUnavailableError('Unusable folder metadata received from the API')`;
     `status !== 'EXISTS'` → `NotFoundError('Folder with uuid <uuid> not found')`
     (`cli/src/services/drive/drive-folder.service.ts:20-28`).
  2. `TrashService.deleteFolder(driveFolder.uuid)` → `DELETE {DRIVE}/folders/{uuid}` — no body
     (`sdk/src/drive/storage/index.ts:474-476`). Response ignored.
- Same quirk as 2.13: trashed folders are rejected as "not found"; nothing prevents passing the root folder
  uuid (server decides — UNVERIFIED).
- Human: `✓ Folder permanently deleted successfully`.
- `--json`: `{ "success": true, "message": "Folder permanently deleted successfully" }`.

---

## 3. Pagination and sorting

`PaginationUtils` (`cli/src/utils/pagination.utils.ts`):

- `MAX_PAGE_SIZE = 1000`.
- `fetchAllPages(fetchPage)`: starts with `cursor = undefined`; loops `do { page = await fetchPage(cursor);
  items.push(...page.items); cursor = page.nextCursor ?? undefined } while (cursor)`. Stops when `nextCursor`
  is `null`/`undefined`/empty string. Throws `Error('Unusable page received from the API')` if `page.items`
  is not an array.
- Pages are fetched **sequentially** within a stream; the folders stream and the files stream run
  **concurrently** with each other (`Promise.all`). Everything is accumulated in memory before printing —
  no streaming output, no user-facing limit/offset flags.
- It is **cursor-based only**. No offsets anywhere in this document. The loop does not stop on a short page; it
  trusts `nextCursor` exclusively.
- `list`: `limit=1000`, `order=ASC`; no `sort` param (server sorts by plain name per SDK doc comment). No
  client-side sorting. Output order: folders (server order) then files (server order).
- `trash-list`: `limit=1000`, `status=TRASHED`, `updatedAt=1970-01-01T00:00:00.000Z` on page 1, `cursor` after.
  No order param. No client-side sorting.

---

## 4. Consolidated endpoint table (this document)

Base = `DRIVE_NEW_API_URL` = `https://gateway.internxt.com/drive`. All requests carry the headers in §1.1
(Bearer JWT). SDK line refs are `sdk/src/drive/storage/index.ts` unless noted.

| # | Command(s) | Method + path | Query | JSON body | Response used | SDK method (line) |
|---|---|---|---|---|---|---|
| 1 | `list` | `GET /folders/v2/content/{uuid}/folders` | `limit=1000&order=ASC[&cursor]` | – | `folders[]`, `nextCursor` | `getFolderFoldersByUuidWithCursor` (412) |
| 2 | `list` | `GET /folders/v2/content/{uuid}/files` | `limit=1000&order=ASC[&cursor]` | – | `files[]`, `nextCursor` | `getFolderFilesByUuidWithCursor` (391) |
| 3 | `create-folder` | `POST /folders` | – | `{plainName, parentFolderUuid}` | `plainName`, `uuid` (whole object in json) | `createFolderByUuid` (103) |
| 4 | `move-file`, `trash-restore-file` | `PATCH /files/{uuid}` | – | `{destinationFolder}` | whole object → json `file` | `moveFileByUuid` (631) |
| 5 | `move-folder`, `trash-restore-folder` | `PATCH /folders/{uuid}` | – | `{destinationFolder}` | whole object → json `folder` | `moveFolderByUuid` (136) |
| 6 | `rename-file` | `PUT /files/{uuid}/meta` | – | `{plainName, type}` | ignored | `updateFileMetaByUUID` (587) |
| 7 | `rename-folder` | `PUT /folders/{uuid}/meta` | – | `{plainName}` | ignored | `updateFolderNameWithUUID` (163) |
| 8 | `trash-file`, `trash-folder` | `POST /storage/trash/add` | – | `{items:[{uuid, type:'file'\|'folder'}]}` | ignored | `addItemsToTrash` (667) |
| 9 | `trash-list` | `GET /folders/sync` | `updatedAt=1970-01-01T00:00:00.000Z` (page 1) or `cursor`; `status=TRASHED`; `limit=1000` | – | `folders[]`, `nextCursor` | `getFoldersSync` (449) |
| 10 | `trash-list` | `GET /files/sync` | same as #9 | – | `files[]`, `nextCursor` | `getFilesSync` (432) |
| 11 | `trash-clear` | `DELETE /storage/trash/all` | – | – | ignored | `Trash.clearTrash` (`sdk/src/drive/trash/index.ts:111`) |
| 12 | `delete-permanently-file` | `GET /files/{uuid}/meta` | – | – | `uuid`, `status` (must be `EXISTS`) | `getFile` (240) |
| 13 | `delete-permanently-file` | `DELETE /files/{uuid}` | – | – | ignored (`{deleted}`) | `deleteFileByUuid` (605) |
| 14 | `delete-permanently-folder` | `GET /folders/{uuid}/meta` | – | – | `uuid`, `status` (must be `EXISTS`) | `getFolderMeta` (813) |
| 15 | `delete-permanently-folder` | `DELETE /folders/{uuid}` | – | – | ignored | `deleteFolderByUuid` (474) |

Endpoints present in the read services but **not called by these 14 commands** (used by webdav/upload paths —
documented here only so nobody assumes otherwise):

| Service method | Endpoint | File |
|---|---|---|
| `UsageService.fetchUsage` | `GET /users/usage` → `.total` | `cli/src/services/usage.service.ts:9-18`, sdk `spaceUsageV2` (703) |
| `UsageService.fetchSpaceLimit` | `GET /users/limit` → `.maxSpaceBytes` | `usage.service.ts:20-29`, sdk `spaceLimitV2` (718) |
| `UsageService.fetchLimits` | `GET /files/limits` | `usage.service.ts:31-40`, sdk `getFileVersionLimits` (990) |
| `DriveFolderService.findExistentFolder` | `POST /folders/content/{uuid}/folders/existence` body `{plainNames:[name]}` | `drive-folder.service.ts:98-112`, sdk (914) |
| `DriveFileService.findExistentFile` | `POST /folders/content/{uuid}/files/existence` body `{files:[{plainName,type}]}` | `drive-file.service.ts:59-87`, sdk (895) |
| `DriveFolderService.getFolderMetaByPath` | `GET /folders/meta?path=<urlencoded>` | `drive-folder.service.ts:30-38`, sdk (933) |
| `DriveFileService.getFileMetadataByPath` | `GET /files/meta?path=<urlencoded>` | `drive-file.service.ts:109-118`, sdk (944) |
| `DriveFileService.replaceFile` | `PUT /files/{uuid}` body `{fileId,size}` | `drive-file.service.ts:33-57` |
| `DriveFileService.createFile` | (file entry creation; see 03-transfers-file-encryption.md) | `drive-file.service.ts:11-31` |

All three `UsageService` values are cached through `CacheService` (keys `FETCH_USAGE_CACHE_KEY`,
`FETCH_SPACE_LIMIT_CACHE_KEY`, `FETCH_LIMITS_CACHE_KEY`); `UsageService.INFINITE_LIMIT = 99 * 1024^4`
(`usage.service.ts:7`), rendered as `infinity` by `FormatUtils.formatLimit` (`format.utils.ts:25-31`).

`cli/src/services/drive/drive-item.service.ts` is a WebDAV-only path→uuid cache layer (SQLite repository);
none of the 14 commands use it. `cli/src/utils/path.utils.ts` (`getPathFileData`) is likewise not used by
these commands (`rename-file` calls `path.parse` directly).

---

## 5. Notable behaviours

1. **Everything is addressed by UUID.** No path arguments, no name lookups in any of these commands.
2. **UUID validation accepts any RFC UUID v1-v8 + nil + max**, despite the "v4" error text (§1.6).
3. **Root folder comes from stored credentials** (`user.rootFolderId`), never from the API (§1.8).
4. **Non-interactive + omitted optional id/destination flag = error** `No <flag> flag has been provided`;
   pass an empty string explicitly for root (§1.5).
5. **Invalid flag value in interactive mode is not fatal**: prints the error and falls into the prompt
   (3 attempts). In non-interactive mode it throws.
6. **No metadata crypto**: only `plainName`/`type` are sent; server-side `name`/`encryptVersion` are opaque.
7. **`rename-file` splits name/ext with `path.parse`**: last dot is the split point; empty `type` is sent as
   `""`; any directory component in the given name is silently discarded (§2.5).
8. **`rename-*`/`trash-*` JSON objects are synthesized locally**; `move-*`/`restore-*`/`create-folder`/`list`
   JSON embeds the raw server response.
9. **`list` and `trash-list` JSON contain raw API DTOs** (not the table rows) under `list.folders` / `list.files`;
   in json mode no table is printed at all.
10. **`trash-list` uses `/folders/sync` + `/files/sync` with `status=TRASHED` from the epoch**, not a trash
    endpoint; it is flat and account-wide (§2.9).
11. **Restore is literally a move** (`PATCH` with `destinationFolder`), defaulting to the root folder, not the
    original location (§2.11).
12. **`delete-permanently-*` first GETs metadata and refuses anything whose status is not `EXISTS`** — so
    already-trashed items cannot be deleted individually; only `trash-clear` removes trashed items (§2.13).
    There is no confirmation prompt on these two commands.
13. **`trash-clear` without confirmation returns `success:false` with exit code 0** (§2.10); `--force`/`-f`
    skips the prompt; non-interactive without force never deletes.
14. **`create-folder` sleeps 500 ms after the API responds** (PB-1446 workaround) and has no duplicate
    handling; SIGINT cancels the in-flight request and exits 1.
15. **Errors are printed to stdout** (via `this.log`) in human mode, prefixed `⚠ Error: `; JSON errors are a
    single-line object with `success:false`, `message`, `command`, optional `requestId`/`code`; exit code 1.
16. **Effective retry count is zero** for these calls, despite `maxRetries: 3` being configured (§1.2).
17. **Dates in tables are local-time** `D MMMM, YYYY [at] HH:mm`; sizes are 1024-based with up to 2 decimals
    and trailing zeros stripped; folders show size `-`. `creationTime`/`modificationTime` are preferred over
    `createdAt`/`updatedAt`.
18. **Aliases use `:` separators** (`create:folder`, `move:file`, `trash:restore:file`,
    `delete:permanently:folder`, …) while canonical ids are hyphenated; `list` has no alias. The oclif
    `topicSeparator` is a space (`cli/package.json:118`), so whether `internxt trash list` (space form)
    resolves to the `trash:list` alias is UNVERIFIED.
19. A `catch` handler re-runs `this.parse(...)` to read `--json`/`--debug`; if the original failure was a
    flag-parsing error, that second parse fails too — resulting behaviour UNVERIFIED.

## 6. Not verified (summary)

- Server-side semantics: 409/duplicate responses for create/rename/move, whether a move un-trashes an item,
  sort order of the sync endpoints, whether children of trashed folders appear individually in `trash-list`,
  whether deleting the root folder is rejected.
- Runtime behaviour of oclif for empty-string flag values with `parseEmpty`, space-separated alias
  resolution, and a double parse failure in `catch`.
- Runtime confirmation that 429 retries never fire (derived from code reading only).
