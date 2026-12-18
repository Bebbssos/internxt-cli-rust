# Official Internxt CLI — WebDAV server, management commands, docker runtime

Research notes from CODE only (READMEs/WEBDAV.md ignored). Paths are relative to `upstream/`.

## 0. Versions

Versions: `@internxt/cli` 1.6.13 with `@internxt/sdk` 1.29.1, `@internxt/inxt-js` 3.3.6 and `@internxt/lib` 1.5.2. See [README.md](README.md#versions-this-describes).

Other libraries (`cli/package.json`): express 5.3.0, body-parser 2.4.0, express-async-handler 1.2.0, fast-xml-builder 1.3.2, fast-xml-parser 5.12.1, pm2 7.1.x, range-parser 1.3.0, selfsigned 5.5.0, typeorm 1.1.3, better-sqlite3 12.11.1. Node engine `^22.13.0 || >=24.11.0`; the Docker image uses `node:24-bookworm-slim` (`cli/Dockerfile:1`).

Exact XML strings in this document were produced by running the same builder calls (same option objects) against the `fast-xml-builder`/`fast-xml-parser` versions upstream ships; they are real output, not hand-written. `path.parse` / `range-parser` / `URLSearchParams` examples were likewise executed.

Things marked **UNVERIFIED** were not confirmed from code; things marked **INFERRED** follow from the code by reasoning but were not executed.

---

## 1. Files, directories, constants

`cli/src/constants/configs.ts:4-17`

| Constant | Value |
|---|---|
| `INTERNXT_CLI_DATA_DIR` | `~/.internxt-cli` (`os.homedir()`) |
| `INTERNXT_CLI_LOGS_DIR` | `~/.internxt-cli/logs` |
| `CREDENTIALS_FILE` | `~/.internxt-cli/.inxtcli` (encrypted JSON `LoginCredentials`) |
| `CLIENT_COMPATIBILITY_CACHE_FILE` | `~/.internxt-cli/client-compatibility.json` |
| `DRIVE_SQLITE_FILE` | `~/.internxt-cli/internxt-cli-drive.db` |
| `WEBDAV_SSL_CERTS_DIR` | `~/.internxt-cli/certs` (`cert.crt`, `priv.key`) |
| `WEBDAV_CONFIGS_FILE` | `~/.internxt-cli/config.webdav.inxt` (plain JSON, NOT encrypted) |
| `WEBDAV_DEFAULT_HOST` | `'127.0.0.1'` |
| `WEBDAV_DEFAULT_PORT` | `'3005'` (string) |
| `WEBDAV_DEFAULT_PROTOCOL` | `'https'` |
| `WEBDAV_DEFAULT_TIMEOUT` | `0` (minutes; 0 = no request timeout) |
| `WEBDAV_DEFAULT_CREATE_FULL_PATH` | `true` |
| `WEBDAV_DEFAULT_CUSTOM_AUTH` | `false` |
| `WEBDAV_DEFAULT_DELETE_FILES_PERMANENTLY` | `false` |

Env config keys (`cli/src/types/config.types.ts:1-11`): `NODE_ENV, DRIVE_WEB_URL, DRIVE_NEW_API_URL, APP_CRYPTO_SECRET, APP_MAGIC_IV, APP_MAGIC_SALT, NETWORK_URL, DESKTOP_HEADER, INXT_SQLITE_JOURNAL_MODE`. Defaults ship in `cli/.env.template` (`DRIVE_NEW_API_URL=https://gateway.internxt.com/drive`, `NETWORK_URL=https://gateway.internxt.com/network`, …); `bin/run.js` loads `<pkg>/.env` with dotenv.

### 1.1 WebDAV config file

Type `WebdavConfig` (`cli/src/types/command.types.ts:32-42`):

```ts
{ host: string; port: string; protocol: 'http'|'https'; timeoutMinutes: number;
  createFullPath: boolean; customAuth: boolean; username: string; password: string;
  deleteFilesPermanently: boolean }
```

- Write: `ConfigService.saveWebdavConfig` (`cli/src/services/config.service.ts:89-96`) — `JSON.stringify(webdavConfig)` to `config.webdav.inxt.tmp` then `rename` (atomic). Also puts it in the in-process `CacheService` under `webdav:config`.
- Read: `readWebdavConfig` (`config.service.ts:98-131`) — returns in-process cache if present (TTL 15 min, `cache.service.ts:1,12`); else reads file, applies `??` defaults per field (username/password default `''`), caches, returns. Any read/parse error → full defaults (not cached).
- **The custom-auth password is stored in plain text** in this JSON file.
- Example file content: `{"host":"127.0.0.1","port":"3005","protocol":"https","timeoutMinutes":0,"createFullPath":true,"customAuth":false,"username":"","password":"","deleteFilesPermanently":false}`.

---

## 2. Commands

All four commands spread `CLIUtils.CommonFlags` (`cli/src/utils/cli.utils.ts:87-103`): `--non-interactive` / `-x` (env `INXT_NONINTERACTIVE`), `--debug` (env `INXT_DEBUG`); and set `enableJsonFlag = true` (oclif `--json`: prints the object returned by `run()`). On error, `catch` → `CLIUtils.catchError` (`cli.utils.ts:265-…`) → with `--json` prints `{"success":false,"message":…,"command":<id>[,"requestId":…][,"code":"CLIENT_VERSION_UNSUPPORTED"]}`, then `this.exit(1)`.

Prerun hooks (`cli/package.json` oclif.hooks.prerun: `version_check`, then `auth_check`):
- `auth_check` (`cli/src/hooks/prerun/auth_check.ts:19`) **skips** `Whoami, Login, LoginLegacy, Logout, Logs, Webdav, WebDAVConfig, autocomplete` — i.e. `webdav`, `webdav-config`, `logs` are not credential-gated by the hook. **`add-cert` is NOT in the skip list**, so `add-cert` requires a valid login (hook calls `AuthService.getAuthDetails()` and `DatabaseService.initialize()`), else exit 1.
- `version_check` (`cli/src/hooks/prerun/version_check.ts:9-18`): commands always allowed even when the client version is "unsupported": `Logout, Logs, WebDAVConfig`, `help*`, `autocomplete*`, and `webdav` **only if argv contains `disable`, `stop` or `status`**. So `webdav enable|start|restart` and `add-cert` are blocked (exit 1) when `GET {DRIVE_NEW_API_URL}/clients/compatibility` says `unsupported` (see §3.6).

### 2.1 `internxt webdav <action>` (`cli/src/commands/webdav.ts`)

- Arg `action` required, options `['enable','start','disable','stop','restart','status']` (`webdav.ts:10-13`). `start`≡`enable`, `stop`≡`disable`. No flags besides common ones.
- Flow (`webdav.ts:28-72`): `PM2Utils.connect()` (connects to / spawns the pm2 daemon) → `readWebdavConfig()` → switch:
  - **enable/start** (`:38-44`, `:86-106`): `AuthService.getAuthDetails()` (throws if not logged in / expired; refreshes token if needed — see §3.4) → `WebDavServer.checkwebDAVCredentials(configs)` (throws `Error('WebDAV CustomAuth is enabled but no username was provided.')` / `'…no password was provided.'` if `customAuth` and trimmed user/pass empty; `webdav-server.ts:86-96`) → `PM2Utils.killWebDavServer()` (pm2 delete, errors ignored) → `PM2Utils.startWebDavServer()` → `webdavServerStatus()` → re-read config. If status `online`: message `Internxt WebDav server started successfully at ${protocol}://${host}:${port}`; else message `WebDav server status: <status>` where status is wrapped by `ux.colorize('red', …)` (ANSI codes can be inside the JSON `message`). **A non-online status after start is still `success: true`, exit 0.**
  - **disable/stop** (`:46-50`, `:108-115`): pm2 delete; message `Internxt WebDav server stopped successfully` (always, even if nothing was running). No auth needed.
  - **restart** (`:52-57`, `:117-133`): auth + credential check as enable; if pm2 status is `online` → delete + start, message `Internxt WebDav server restarted successfully`; otherwise does NOT start, message `Internxt WebDav server is not running, it wont be restarted` (warning, still success).
  - **status** (`:59-62`, `:135-140`): message `Internxt WebDAV server status: ${status}`. No auth needed.
  - then `PM2Utils.disconnect()`.
- Return / `--json` shape: `{ "success": boolean, "message": string, "action": "<arg as typed>" }` (`webdav.ts:71`). (`success:false` only in the unreachable `default` branch.)
- Status values (`cli/src/utils/pm2.utils.ts:4-5,64-81`): `'online'|'stopping'|'stopped'|'launching'|'errored'|'one-launch-status'|'offline'|'unknown'`. `offline` = pm2 has no process with that name; `unknown` = process without `pm2_env.status`. NOTE: status is the **pm2 process state**, not a liveness probe of the HTTP port.

**Daemonization (pm2)** — `cli/src/utils/pm2.utils.ts`:
- App name: `'Internxt CLI WebDav'` (`:8`).
- Start (`:83-100`): `pm2.start({ wait_ready: true, script: path.join(__dirname, '../webdav/index.js'), name: 'Internxt CLI WebDav' })` → script is `dist/webdav/index.js` (compiled `src/webdav/index.ts`). **No args, no interpreter args, no explicit env/cwd** — configuration reaches the server only through `~/.internxt-cli/config.webdav.inxt`, `~/.internxt-cli/.inxtcli` and inherited environment.
- `wait_ready: true` but the server code never calls `process.send('ready')` (grep for `'ready'` in `cli/src` finds nothing) → pm2 waits for its `listen_timeout` fallback before marking the process online (pm2 `lib/God.js:328-332`: `listen_timeout || cst.GRACEFUL_LISTEN_TIMEOUT`; the default value of that constant is UNVERIFIED, believed 3000 ms).
- Stop: `pm2.delete(name)`, callback error ignored (`:56-62`).
- The pm2 daemon is never killed (`clean()` exists, `:27-41`, but is unused — TODO re pm2 issue 4825).
- pm2 autorestarts the script on crash (pm2 default behaviour; UNVERIFIED limits). `process.on('uncaughtException')` in the server only logs (`cli/src/webdav/index.ts:30-32`), so the process tends to stay up.
- `scripts/restart-webdav.js` runs `node ./bin/run.js webdav restart` and always exits 0 (used as an npm lifecycle helper; wiring in package.json scripts not part of this document).

### 2.2 `internxt webdav-config` (`cli/src/commands/webdav-config.ts`)

No args. Flags (`:17-77`):

| Flag | Char | Type | Notes |
|---|---|---|---|
| `--host` | `-l` | string | listening host; no validation; skipped if empty string |
| `--port` | `-p` | string | validated by `validateTCPIntegerPort`: `/^\d+$/` and 1..65535 (`validation.service.ts:29-31`), else `NotValidPortError` "Port should be a number between 1 and 65535". Stored as **string** |
| `--https` | `-s` | boolean | `exclusive: ['http']` → `protocol='https'` |
| `--http` | `-h` | boolean | `exclusive: ['https']` → `protocol='http'`. (**`-h` is http, not help**) |
| `--timeout` | `-t` | integer, `min: 0` | minutes → `timeoutMinutes` (set when `!== undefined`, so 0 is accepted) |
| `--[no-]createFullPath` | `-c` | boolean, `allowNo` | "Auto-create missing parent directories during file uploads." |
| `--[no-]customAuth` | `-a` | boolean, `allowNo`, default undefined | |
| `--username` | `-u` | string | run through `CLIUtils.getValueFromFlag` with `validateStringIsNotEmpty` (trim().length>0); error `EmptyCustomAuthUsernameError` "Custom auth username can not be empty"; interactive prompt 'What is the custom auth username?' (type input) unless non-interactive |
| `--password` | `-w` | string | same; `EmptyCustomAuthPasswordError` "Custom auth password can not be empty"; prompt 'What is the custom auth password?' (type password). **Only processed when the flag is truthy** — there is no prompt if the flag is omitted |
| `--[no-]deleteFilesPermanently` | `-d` | boolean, `allowNo`, default undefined | |

Behaviour (`:80-144`): read current config → apply each provided flag (merge; unspecified fields keep stored/default values) → if resulting `customAuth` is true and (`!username || !password`) throw `MissingCredentialsWhenUsingAuthError` "When using custom WebDAV authentication, both username and password must be provided" (nothing saved) → `saveWebdavConfig` → output.

- Message: `'On the next start, the WebDAV server will use the next config: ' + JSON.stringify(printWebdavConfig)` where `printWebdavConfig = {...webdavConfig, password: undefined}` (password key dropped by JSON.stringify).
- `--json`: `{ "success": true, "message": "...", "config": { host, port, protocol, timeoutMinutes, createFullPath, customAuth, username, deleteFilesPermanently } }` (no password).
- With no flags it just re-saves and prints the current config (acts as "show config").
- Does NOT restart the server. Effect on a running server: host/port/protocol/timeout/customAuth+user+pass are captured once at server start (`webdav-server.ts:99-119`); `createFullPath` and `deleteFilesPermanently` are re-read per request via `readWebdavConfig()` whose in-process cache expires after 15 min → **those two change in a running server within ≤15 minutes without restart** (INFERRED from `config.service.ts:98-117`, `webdav-folder.service.ts:57`, `webdav.utils.ts:107`).

### 2.3 `internxt add-cert` (alias `add:cert`) (`cli/src/commands/add-cert.ts`)

- `certPath = ~/.internxt-cli/certs/cert.crt`; script dir `path.join(__dirname,'../../scripts')` (`:19-22`).
- win32: `powershell -ExecutionPolicy Bypass -File "<scripts>/add-cert.ps1" -certPath "<certPath>"` — script self-elevates (RunAs) and adds the cert to `Root` / `LocalMachine` store (`scripts/add-cert.ps1`).
- darwin/linux: `bash "<scripts>/add-cert.sh" "<certPath>"` (`scripts/add-cert.sh`): macOS `sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain`; Debian-like (`/usr/local/share/ca-certificates/` exists) `sudo cp` + `sudo update-ca-certificates`; Fedora-like (`/etc/pki/ca-trust/source/anchors/`) `sudo cp` + `sudo update-ca-trust -i`; Arch (`/etc/ca-certificates/trust-source/anchors/`) `sudo cp` + `sudo trust extract-compat`; else echo "Local certificates folder not found", exit 1.
- Other platforms: `Error('Unsupported OS: <platform>')`.
- stdout of the script is logged; on failure stderr logged and error rethrown.
- Output: `Certificate successfully added to the trusted store.`; `--json`: `{ "success": true, "message": "Certificate successfully added to the trusted store." }`.
- Does not generate the cert — it must already exist (created on first HTTPS server start, §3.2). Requires login (see hooks above).

### 2.4 `internxt logs` (`cli/src/commands/logs.ts`)

Prints `Internxt CLI logs are located at ${INTERNXT_CLI_LOGS_DIR}`; `--json`: `{ "success": true, "message": "...", "path": "<home>/.internxt-cli/logs" }`. Only prints the path — does not tail or show logs.

Log files (`cli/src/utils/logger.utils.ts`), winston JSON lines with timestamp, `defaultMeta {service, version, os, node}`; each file `maxsize` 40 MiB, `maxFiles` 5, `tailable`:
- `internxt-cli-error.log` (level error), `internxt-cli-combined.log` — `service: 'internxt-cli'`
- `internxt-webdav-error.log` (level error), `internxt-webdav-combined.log` — `service: 'internxt-webdav'`
- If `NODE_ENV !== 'production'`, both loggers also log to console (`winston.format.simple()`) — in the pm2 process this ends up in pm2's own log files.

---

## 3. Server bootstrap

### 3.1 Process entry — `cli/src/webdav/index.ts`

1. `dotenv.config({ quiet: true })` (`:11`) — loads `.env` from the **process cwd** (not package dir; the CLI's `bin/run.js` already loaded `<pkg>/.env` and pm2 passes the caller's environment to the child — INFERRED/UNVERIFIED for pm2 env inheritance).
2. `init()` (`:13-28`): ensure `~/.internxt-cli`, `certs`, `logs` dirs exist → `DatabaseService.initialize()` → `DatabaseService.clear()` (= `dataSource.synchronize(true)`: **drops and recreates the sqlite schema on every server start**) → `AuthService.getAuthDetails()` → `SdkManager.init({ token })` → `new WebDavServer(express()).start()`; start failure is only logged (`'Failed to start WebDAV server'`). If `getAuthDetails()` throws (not logged in), `init()` rejects as an unhandled rejection (no `.catch` on `init()`; only `uncaughtException` is hooked) — INFERRED: the process dies and pm2 restarts it.
3. `process.on('uncaughtException')` → log `'Unhandled exception:'`, keep running.

### 3.2 `WebDavServer.start()` — `cli/src/webdav/webdav-server.ts:98-128`

1. `configs = readWebdavConfig()`; `checkwebDAVCredentials(configs)`.
2. `app.disable('x-powered-by')`.
3. Start middlewares in this exact order (`:49-62`):
   1. `RequestLoggerMiddleware({ enable: true })`
   2. `WebDAVAuthMiddleware(configs)` (custom Basic auth)
   3. `ClientVersionMiddleware`
   4. `AuthMiddleware()` (Internxt credential load/refresh)
   5. `bodyParser.text({ type: ['application/xml', 'text/xml'] })`
   6. `MkcolMiddleware`
4. Handlers (`:68-84`), all on path regex `/(.*)/`, each wrapped in `express-async-handler` (rejections → `next(err)`), registered in this order: `head, get, options, propfind, put, lock, unlock, mkcol, delete, proppatch, move, copy`. (HEAD has its own handler registered before GET.) Any other method (POST, PATCH, REPORT, …) matches nothing → Express default 404 (HTML "Cannot POST /…"), after passing the auth middlewares.
5. End middleware: `ErrorHandlingMiddleware`.
6. `void this.checkCompatibility()` and `setInterval(checkCompatibility, 5*60*1000).unref()` (`:31,106-107`).
7. Server: `protocol === 'http'` → `http.createServer(app)`; otherwise `https.createServer(await NetworkUtils.getWebdavSSLCerts(configs), app)` with `{cert, key}`.
8. `server.requestTimeout = configs.timeoutMinutes * 60 * 1000` (`:119`; default 0 = disabled). No other timeouts are changed (Node defaults for `headersTimeout`, `keepAliveTimeout`, `timeout` apply).
9. `server.listen(Number(configs.port), configs.host, undefined, cb)`; logs `Internxt ${clientVersion} WebDav server listening at ${protocol}://${host}:${port}` + `' (with custom authentication)'` if enabled.

Mount point: the Drive root is served at URL path `/` — no path prefix.

**Body handling**: only `application/xml` and `text/xml` bodies are parsed, into a **string** `req.body` (body-parser text; default size limit 100kb → larger XML body ⇒ body-parser error with status 413, rendered by the error middleware). For other content types `req.body` is `undefined` (body-parser 2.x `lib/read.js:52-54`) and the raw stream is left for handlers (PUT pipes `req`).
- QUIRK (INFERRED, not executed): a `PUT` whose `Content-Type` is `application/xml` or `text/xml` has its body consumed by body-parser before the PUT handler runs, so the handler would stream an already-consumed request (and >100kb gives 413).

**TLS / self-signed cert** — `cli/src/utils/network.utils.ts:19-80`:
- Paths: `~/.internxt-cli/certs/cert.crt`, `~/.internxt-cli/certs/priv.key` (PEM, utf8).
- `getWebdavSSLCerts` (`:33-57`): if either file missing → generate+save new. Else read both; parse `validTo` via `new X509Certificate(cert)`; if `now > validTo` → regenerate. **Not regenerated when the configured host changes** (CN/SAN stay those of the host at generation time).
- Generation (`:64-80`): `selfsigned.generate([{name:'commonName', value: configs.host}], { notAfterDate: now + 365 days, algorithm: 'sha256', keySize: 2048, extensions: [{ name:'subjectAltName', altNames:[{ type: 2, value: configs.host }] }] })`. SAN is always type 2 (**dNSName**) even when host is an IP like `127.0.0.1` / `0.0.0.0`. RSA-2048, SHA-256, validity 365 days from generation (notBefore = now).
- Save is `writeFile` ×2 and is not awaited by the caller (`:26`).

### 3.3 Request logger — `cli/src/webdav/middewares/request-logger.middleware.ts`

On every request: `webdavLogger.info("[METHOD] <req.url> - Start (<content-length or 0>B)")`; wraps `res.end` to log `"[METHOD] <req.url> - <statusCode> (<ms>ms)"`. Runs before auth so 401s are logged.

### 3.4 Auth

**(a) Custom Basic auth** — `cli/src/webdav/middewares/webdav-auth.middleware.ts`. Only when `configs.customAuth` (value captured at server start):
- no `Authorization` header → 401 "Missing Authorization header."
- not starting with `'Basic '` (case-sensitive) → 401 "Unsupported authentication method. Only Basic authentication is supported."
- decode base64 → utf-8 → `credentials.split(':')` → `[username, password]` = **first two segments only** (a password containing `:` is truncated at the first `:` and can never match a stored password containing `:`). Empty user or pass → 401 "Invalid authentication credentials format."
- `username !== configs.username || password !== configs.password` (plain `!==`, not constant-time) → 401 "Authentication failed. Please check your WebDAV custom credentials."
- 401 response: header `WWW-Authenticate: Basic realm="Internxt WebDAV"`, body `<?xml version="1.0" encoding="utf-8" ?><D:error xmlns:D="DAV:"><D:responsedescription>MESSAGE</D:responsedescription></D:error>`; **no explicit Content-Type is set** (Express `res.send(string)` default → `text/html; charset=utf-8`).
- When `customAuth` is false: **no authentication at all** — any client that can reach the port has full access (any `Authorization` header is ignored).

**(b) Internxt credentials** — `cli/src/webdav/middewares/auth.middleware.ts`:
- If `CacheService` has `auth:details` (TTL 15 min): `SdkManager.init({ token: cached.token })`, next.
- Else `AuthService.getAuthDetails()` (`cli/src/services/auth.service.ts:83-123`) then cache result for 15 min:
  1. `ConfigService.readUser()` → decrypts `~/.internxt-cli/.inxtcli`. Missing token or mnemonic → `MissingCredentialsError` "Missing credentials, please login first".
  2. `validateTokenAndCheckExpiration(token)` (from `@internxt/lib`) and `validateMnemonic` (bip39). `INVALID` token or bad mnemonic → `InvalidCredentialsError` ("Corrupted credentials, please login again"); `EXPIRED` → `ExpiredCredentialsError` ("The session has expired, please login again").
  3. `REFRESH_REQUIRED` → `refreshUserToken` (`:168-204`): **`GET /users/cli/refresh`** (`sdk/src/drive/users/index.ts:85-89`) with the old token; new creds = `{user: {...newCreds.user, mnemonic (kept), keys.ecc.privateKey (kept), keys.ecc.publicKey/kyber from response}, token: newCreds.newToken}`; saved back to the credentials file (`saveUser`, which also refreshes the cache). On refresh failure: credentials file is cleared only for Invalid/Expired errors or HTTP 4xx other than 408/429 (never for client-version-unsupported), then rethrown.
  4. `SdkManager.init({ token })`.
- Errors: client-version-unsupported → `next(error)` (error middleware → 403). Anything else → **401** with `WWW-Authenticate: Basic realm="Internxt WebDAV"` and the same `D:error` XML body with `error.message` (default "Authentication required to access this resource."); no explicit Content-Type. Logged as `Error from AuthMiddleware: …`.
- So when the CLI is logged out, every WebDAV request returns 401 + Basic challenge (clients will prompt for a password that can never work unless customAuth is on).
- Consequence of the cache: token expiry/refresh is evaluated at most every 15 minutes; the process picks up a re-login from disk only after the cached entry expires (docker keepalive instead restarts the server via `webdav enable`).

All Drive API calls carry SDK headers (`sdk/src/shared/headers/index.ts`): `content-type: application/json; charset=utf-8`, `internxt-version: 1.6.13`, `internxt-client: internxt-cli`, `Authorization: Bearer <token>`, `x-internxt-desktop-header: <DESKTOP_HEADER>` (INFERRED for the last from `SdkManager.getAppDetails` `sdk-manager.service.ts:58-64`). `SdkManager.init` sets `retryOptions.maxRetries = 3` (`sdk-manager.service.ts:10,24-32`): the SDK is meant to retry on HTTP 429 with a `retry-after` header (`sdk/src/shared/http/retryWithBackoff.ts`), but the thrown `AxiosResponseError` carries no `headers`, so that retry never fires (see [01-auth-session-crypto.md](01-auth-session-crypto.md) §6).

### 3.5 MKCOL middleware — `cli/src/webdav/middewares/mkcol.middleware.ts`

Only for `req.method === 'MKCOL'`:
- If a Content-Type header exists and its lowercased/trimmed value is not **exactly** `application/xml` or `text/xml` → `UnsupportedMediaTypeError` 415 "Unsupported Media Type". (So `application/xml; charset=utf-8` → 415. A non-XML content type → 415.)
- If `req.body && Object.keys(req.body).length > 0` → 415 (a non-empty XML body string has index keys → 415).
- Thrown synchronously → Express error middleware.

### 3.6 Client-version gate — `client-version.middleware.ts`, `webdav-server.ts:38-47`, `cli/src/services/client-compatibility.service.ts`

- `ClientVersionGate` holds a process-lifetime `blockedError` (never cleared except by restart). `ClientVersionMiddleware` calls `next(blockedError)` → if blocked, **every request is answered 403** with the error XML, without touching the API.
- `checkCompatibility` runs at start and every 5 min: `ClientCompatibilityService.evaluate()`:
  - skipped entirely if env `INXT_SKIP_VERSION_CHECK` is set to anything other than `''`/`0`/`false`.
  - cache file `~/.internxt-cli/client-compatibility.json` `{clientVersion, apiUrl, checkedAt, compatibility?, recommendedWarnedAt?}`, invalid if version or apiUrl differ; TTL 6 h (an `unsupported` verdict is never re-fetched).
  - fetch: **`GET {DRIVE_NEW_API_URL}/clients/compatibility`** with `basicHeaders` (no auth token), timeout 2000 ms; body `{status: 'up_to_date'|'update_recommended'|'deprecated'|'unsupported', message?, recommendedVersion?, sunsetAt?}`; failures ignored.
  - `unsupported` → `ClientVersionUnsupportedError` (statusCode 403) → gate blocks. `deprecated` → warning each evaluation; `update_recommended` → warning at most hourly. Warnings are logged once per distinct text as `[CLIENT VERSION] …`.
- Also any API error whose body has `errorCode === 'CLIENT_VERSION_UNSUPPORTED'` (`errors.utils.ts:91-94`) flowing into the error middleware blocks the gate.
- Error message format: `"<api message or 'This version of the Internxt CLI is no longer supported.'> Installed version: 1.6.13[, recommended version: X]. <Update with: npm install -g @internxt/cli@latest | Pull the latest image with: docker pull internxt/webdav:latest>"` (docker variant when `INXT_RUNTIME=docker`).

### 3.7 Error middleware — `cli/src/webdav/middewares/errors.middleware.ts` + `ErrorUtils.toWebDavStatus` (`cli/src/utils/errors.utils.ts:147-164`)

Response for any error passed to `next(err)` / thrown in a handler:
- message = `err.message` (or `'Something went wrong'` if not an Error) + ` [<detail>]` where detail = `err.data.message` (string, or array joined with `', '`) when the error carries an API response body.
- Logged as `[ERROR MIDDLEWARE] [METHOD - url] <message>[ (requestId: …)]\nStack: …` (not logged for version-unsupported).
- Headers: `Content-Type: application/xml; charset="utf-8"`; `Retry-After: <n>` when applicable.
- Body (exact): `<?xml version="1.0" encoding="utf-8" ?><D:error xmlns:D="DAV:"><D:responsedescription>MESSAGE</D:responsedescription></D:error>` (message XML-escaped: `& < > "` → `&amp; &lt; &gt; &quot;`).
- If `!req.complete` (request body not fully received) → `req.destroy()` (connection reset) after sending; otherwise connection kept alive.

Status mapping:

| Condition | Status | Extra |
|---|---|---|
| error has numeric `statusCode` (own error classes, body-parser errors) | that code | `Retry-After: err.retryAfter` (default 5) only for `ServiceUnavailableError` |
| else no numeric `status` (plain `Error`, TypeError, URIError…) | **500** | |
| has `status` but no response body (`data` key absent — e.g. SDK `AxiosUnknownError`, network failure) OR status ∈ {408, 425, 429} or ≥500 | **503** | `Retry-After: 5` |
| API status 401 or 403 | **502** | |
| any other API status (400, 404, 409, 422 …) | passed through as-is | |

Own error classes (`errors.utils.ts:173-292`): `ConflictError` 409, `NotFoundError` 404, `ServiceUnavailableError` 503 (+retryAfter, default 5), `BadGatewayError` 502, `ClientVersionUnsupportedError` 403, `BadRequestError` 400, `UnsupportedMediaTypeError` 415, `MethodNotAllowed` 405, `NotImplementedError` 501, `PreconditionFailedError` 412, `RangeNotSatisfiableError` 416.

SDK error shapes (`sdk/src/shared/types/errors.ts`): `AxiosResponseError {message, request, data, status, xRequestId}` (HTTP response received); `AxiosUnknownError {message, request, status: 500|400, code}` (no response; **no `data`** → treated as 503 above).

---

## 4. Path handling and Drive item resolution

### 4.1 URL → resource — `WebDavUtils.getRequestedResource(req.url)` (`cli/src/utils/webdav.utils.ts:30-58`)

```
decodedUrl = decodeURIComponent(requestUrl).replaceAll('/./', '/')
parsedPath = path.parse(decodedUrl)            // node:path (POSIX on linux/mac; win32 semantics on Windows!)
parentPath = normalizeFolderPath(path.dirname(decodedUrl))   // ensure leading and trailing '/'
resource = { url: decodedUrl, name: parsedPath.base, path: parsedPath, parentPath }
```

- `req.url` is the raw request target **including any query string** — it is not stripped (`/a/b/?x=1` → base `?x=1`).
- The whole URL is decoded with one `decodeURIComponent` call (so `%2F` becomes a path separator; a malformed `%` sequence throws `URIError` → 500).
- No `..` normalization, no duplicate-slash collapsing; only `/./` is collapsed. The decoded path string is sent verbatim to the Drive API as the `path` query param.
- Trailing slash is semantically meaningful (see 4.2) and is preserved in `resource.url`.
- Executed `path.parse` examples: `/a/b/` → `{dir:'/a', base:'b', name:'b', ext:''}`, dirname `/a`; `/` → `{dir:'/', base:'', name:''}`; `/file.` → `{base:'file.', name:'file', ext:'.'}`; `/.bashrc` → `{name:'.bashrc', ext:''}`; `/a.tar.gz` → `{name:'a.tar', ext:'.gz'}`.
- File name split used everywhere for files: `plainName = path.name`, `type = path.ext.replace('.', '')` (so `file.` → plainName `file`, type `''` — trailing dot lost; no extension → type `''`).

Other helpers: `joinURL = path.posix.join` (`:14-16`); `removeHostFromURL` (`:18-28`): if the value doesn't start with `/` or `http(s)://` prefix `https://`; `new URL()`; strip `origin + '/'` from `href`; ensure leading `/` — result is still percent-encoded and **keeps query/hash** (executed: `http://h:3005/a%20b/c%2Fd?x=1#f` → `/a%20b/c%2Fd?x=1#f`). NOTE: a Destination that is an absolute path (starts with `/`) is passed to `new URL()` without a base → throws `TypeError: Invalid URL` → **500** (INFERRED from `:20-24`: the `https://` prefix is only added when it does NOT start with `/`).

`XMLUtils.encodeWebDavUri(uri) = encodeURIComponent(uri).replaceAll('%2F', '/')` (`cli/src/utils/xml.utils.ts:31-33`) — used for every `D:href` (executed: `/a b/ü'().txt` → `/a%20b/%C3%BC'().txt`). hrefs are path-absolute, no scheme/host.

### 4.2 Resource → Drive item

Three lookups (`webdav.utils.ts:60-104`):
- `getDriveFileFromResource(url)` → `DriveItemService.getFileByPath(url)`; returns `undefined` if the thrown error has status/statusCode 404.
- `getDriveFolderFromResource(url)` → `DriveItemService.getFolderByPath(url)`; same.
- `getDriveItemFromResource(resource)`:
  - URL ends with `/` → **folder lookup only**.
  - else: read sqlite cache `getByPath(url)`; if the cached type is `folder` try folder first then file, otherwise **file first then folder** (two lookups for an uncached missing path). If the first lookup throws `ServiceUnavailableError` it is remembered, the second is tried; if the second finds nothing the 503 is rethrown (so "inconclusive" never degrades to 404). Other errors propagate.

`DriveItemService` (`cli/src/services/drive/drive-item.service.ts:66-116`), for `getFileByPath(path)` (folder variant symmetric):
1. `cached = DriveItemRepository.getByPath(path, 'file')`.
2. If cached: **`GET /files/{uuid}/meta`** (`getFileMetadata`, `drive-file.service.ts:96-107`; throws our `NotFoundError` if `status !== 'EXISTS'`). Success → refresh the cache row (`path`, `updatedAt=now`) and return. Failure → log warn 'File metadata by uuid failed, falling back to path lookup'; delete the cache row only if the error is a 404; fall through.
3. **`GET files/meta?path=<urlencoded path>`** (`getFileMetadataByPath`, `:109-118`; `NotFoundError` if status ≠ EXISTS). Success → upsert cache row `{uuid, path, type:'file', createdAt: now, updatedAt: now}`.
4. Failure → `ErrorUtils.toLookupError` (`errors.utils.ts:106-140`):
   - body `errorCode === CLIENT_VERSION_UNSUPPORTED` → `ClientVersionUnsupportedError` (403)
   - status 404, **400, 414, 422** → `NotFoundError('File not found at path: <path>')` (404; malformed/over-long path treated as absent)
   - status 401/403 (with body) → `BadGatewayError` 502 "The Internxt API rejected this session while looking up <path>, log in again with 'internxt login'"
   - no status, or no response body, or anything else → `ServiceUnavailableError` 503 "<File|Folder> lookup at path <path> could not be completed, retry later" (+ `Retry-After: 5`)

Folder: cached → **`GET folders/{uuid}/meta`** (`drive-folder.service.ts:20-28`); else **`GET folders/meta?path=<path>`** (`:30-38`); `status !== 'EXISTS'` → NotFound (trashed/deleted items are invisible).

Query encoding: `new URLSearchParams({ path })` (`sdk/src/drive/storage/index.ts:933-946`) — application/x-www-form-urlencoded: `/`→`%2F`, space→`+` (executed: `/a b/ü+&.txt` → `path=%2Fa+b%2F%C3%BC%2B%26.txt`). Root is `path=%2F`. Folder paths are sent exactly as in the request (with or without trailing slash).

Metadata sanity: `DriveUtils.assertUsableMeta` — response without `uuid` → `ServiceUnavailableError('Unusable file|folder metadata received from the API')` (`cli/src/utils/drive.utils.ts:12-16`).

Internal item model (`cli/src/types/drive.types.ts`, `drive.utils.ts:25-58`):
- File: `{itemType:'file', uuid, status, folderUuid, size: Number(size) (non-finite→0), name: plainName, bucket, createdAt, updatedAt, creationTime (?? createdAt), modificationTime (?? updatedAt), fileId, type}` (Dates).
- Folder: `{itemType:'folder', uuid, bucket, status, name: plainName, parentUuid, createdAt, updatedAt, creationTime, modificationTime}`.

### 4.3 ETag — `webdav.utils.ts:124-139`

`"` + hex(sha256( parts.join('|') )) + `"` where parts = `[uuid, (file ? size : '-'), createdAt.getTime(), updatedAt.getTime(), creationTime.getTime(), modificationTime.getTime()]` (null/undefined → `-`; times are epoch **milliseconds**, size is the JS number rendered in decimal). Strong ETag, 64 hex chars, quoted. Example input string: `0b4e…uuid|1234|1700000000000|1700000000000|1700000000000|1700000000000`; folder: `uuid|-|…`. Not content-derived; changes whenever any timestamp changes. In XML the quotes are emitted as `&quot;`.

### 4.4 Auto-creating parent folders — `cli/src/services/webdav/webdav-folder.service.ts`

Used by PUT, MKCOL and MOVE as `getDriveFolderItemFromPath(parentPath) ?? createParentPathOrThrow(parentPath)`:
- `getDriveFolderItemFromPath(path)` (`:13-16`): `getRequestedResource(path, decodeUri=false)` then folder lookup of the (already decoded) path with trailing slash.
- `createParentPathOrThrow` (`:56-71`): if config `createFullPath` is false → `ConflictError` **409** with message (multi-line template literal) ``Parent folders not found on Internxt Drive at <parentPath>,\n        createFullPath flag is set to: false``. Else split `parentPath` on `/`, start at `user.rootFolderId` (from `getAuthDetails()`), and for each segment: lookup folder by accumulated path (`/a/`, `/a/b/`, … — each a cached-uuid or `folders/meta?path=` call) `??` `createOrReuseFolder`.
- `createFolder` (`:18-36`): **`POST /folders`** `{plainName, parentFolderUuid}` then **`sleep(500 ms)`** (workaround for PB-1446) → `DriveUtils.createFolderResponseToItem` (status forced `EXISTS`).
- `createOrReuseFolder` (`:38-54`): on "already exists" error (message contains `already exists` OR error.status === 409) → **`POST /folders/content/{parentUuid}/folders/existence`** `{plainNames:[name]}` → first `existentFolders` entry, else rethrow.
- Auto-created folders are NOT written to the sqlite cache here (only later lookups cache them).
- Default `createFullPath = true` ⇒ by default **PUT/MKCOL/MOVE into a non-existent parent silently creates the whole ancestor chain** (deviates from RFC 4918's 409).

### 4.5 Delete vs trash — `WebDavUtils.deleteOrTrashItem` (`webdav.utils.ts:106-122`)

- config `deleteFilesPermanently` true → **`DELETE /files/{uuid}`** or **`DELETE /folders/{uuid}`** (`trash.service.ts:23-39`; SDK `index.ts:605-607`, `:474-476`).
- else (default) → **`POST /storage/trash/add`** body `{ items: [{ type: 'file'|'folder', uuid }] }` (`trash.service.ts:18-21`; SDK `:667-675`).
- then remove the uuid row from the sqlite cache. (Cached rows for descendants of a trashed folder are not removed.)

---

## 5. Method handlers

Common: every handler first passes the middleware chain of §3.2. Success responses built with `res.send()`/`res.status(x).send()` and no body have `Content-Length: 0` implied by Express (UNVERIFIED exact headers Express adds, e.g. its own weak `ETag` on non-empty `send()` bodies when no ETag is set). No handler evaluates `If`, `If-Match`, `If-None-Match`, `If-Modified-Since`, `If-Unmodified-Since`, `If-Range`, or `Expect` (Node's http server answers `Expect: 100-continue` automatically — Node default, UNVERIFIED). Lock tokens are never checked.

### 5.1 OPTIONS — `cli/src/webdav/handlers/OPTIONS.handler.ts`

No Drive calls, no existence check; decided purely by the decoded URL shape. Always `200`, empty body, header `DAV: 1, 2, ordered-collections` and `Allow`:

| URL | Allow |
|---|---|
| `/` or `` | `DELETE, GET, HEAD, LOCK, MKCOL, MOVE, OPTIONS, PROPFIND, PROPPATCH, PUT, UNLOCK` |
| ends with `/` | `DELETE, HEAD, LOCK, MKCOL, MOVE, OPTIONS, PROPFIND, PROPPATCH, UNLOCK` |
| otherwise | `DELETE, GET, HEAD, LOCK, MOVE, OPTIONS, PROPFIND, PROPPATCH, PUT, UNLOCK` |

COPY is never advertised. OPTIONS still requires auth (custom Basic if enabled; 401 if CLI is logged out). No CORS headers anywhere.

### 5.2 PROPFIND — `cli/src/webdav/handlers/PROPFIND.handler.ts`

1. `resource` → `getDriveItemFromResource` (§4.2). Not found → 404 `Resource not found on Internxt Drive at <url>`.
2. `Content-Type: application/xml; charset="utf-8"`, status **207**.
3. **The request body is never read** — always behaves like allprop with a fixed property set; `propname`/specific `prop` requests are ignored, and there is never a 404 propstat for unknown props.
4. File → one `D:response`. Folder → `Depth` header (default `'1'`): `'0'` → the folder only; **anything else (`1`, `infinity`, garbage) → folder + immediate children** (no recursion, no 403 for infinity).
5. Children (`getFolderChildsXMLNode`, `:94-175`): `DriveFolderService.getFolderContent(uuid)` → in parallel, fully paginated (`PaginationUtils.fetchAllPages`, page size 1000, loop while `nextCursor`):
   - **`GET /folders/v2/content/{uuid}/folders?limit=1000&order=ASC[&cursor=…]`** → `{folders, nextCursor}`
   - **`GET /folders/v2/content/{uuid}/files?limit=1000&order=ASC[&cursor=…]`** → `{files, nextCursor}`
   Response order: self, then **all folders, then all files** (API order within each). Child href = `joinURL(relativePath, plainName, '/')` for folders (trailing slash) and `joinURL(relativePath, type ? plainName.type : plainName)` for files. All children are upserted into the sqlite cache `{uuid, path, type, createdAt, updatedAt: now}`.
6. Root folder (`resource.url === '/'`) self node uses `driveFolderRootStatsToXMLNode` (`:177-212`) which additionally calls (each cached in-process 15 min, `usage.service.ts`): **`GET /users/usage`** → `.total`, **`GET /users/limit`** → `.maxSpaceBytes`. These are fetched even for Depth 0.

Date format (`FormatUtils.formatDateForWebDav`, `format.utils.ts:18-23`): dayjs UTC `ddd, DD MMM YYYY HH:mm:ss [GMT]` (RFC 1123), invalid date → now.

**Property sets** (element order is exactly as listed):

- **File** (`:237-257`): `D:resourcetype` (empty), `D:getetag`, `D:displayname` (= `name.type` or `name`), `D:getcontenttype` (= `mime.lookup(displayName) || 'application/octet-stream'`, mime-types package), `D:getlastmodified` (= `modificationTime ?? updatedAt`), `D:getcontentlength` (= size).
- **Non-root folder** (`:214-235`): `D:displayname` (folder plainName), `D:getlastmodified` (= **`updatedAt`**, not modificationTime), `D:getcontentlength` = `0`, `D:getcontenttype` = `httpd/unix-directory`, `D:getetag`, `D:resourcetype` → `D:collection`.
- **Root folder** (`:184-210`): `D:getcontenttype` = `httpd/unix-directory`, `D:getetag`, `x1:lastmodified xmlns:x1="SAR:"` (= updatedAt), `x2:executable xmlns:x2="http://apache.org/dav/props/"` = `F`, `x3:Win32FileAttributes xmlns:x3="urn:schemas-microsoft-com:"` = `00000030`, `D:quota-available-bytes` = `spaceLimit - totalUsage` (can go negative), `D:quota-used-bytes` = `totalUsage`, `D:resourcetype` → `D:collection`. **Root has no `D:displayname`, no `D:getlastmodified`, no `D:getcontentlength`.**
- Never returned: `creationdate`, `supportedlock`, `lockdiscovery`, `getcontentlanguage`, quota on non-root folders.
- Each response has exactly one `D:propstat` with `D:status` = `HTTP/1.1 200 OK`; note `D:status` comes **before** `D:prop`.

Exact wire format (no whitespace/newlines between elements; single `xmlns:D="DAV:"` on the root; prefix always `D:`):

Single file PROPFIND (builder opts `{arrayNodeName:'D:response'}` — empty resourcetype is an open/close pair):
```xml
<?xml version="1.0" encoding="utf-8" ?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/a%20b/f.txt</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:resourcetype></D:resourcetype><D:getetag>&quot;abc&quot;</D:getetag><D:displayname>f &amp; &lt;x&gt;.txt</D:displayname><D:getcontenttype>text/plain</D:getcontenttype><D:getlastmodified>Mon, 01 Jan 2024 00:00:00 GMT</D:getlastmodified><D:getcontentlength>12</D:getcontentlength></D:prop></D:propstat></D:response></D:multistatus>
```
Folder PROPFIND (opts `{arrayNodeName:'D:response', ignoreAttributes:false, suppressEmptyNode:true}` — empty nodes self-close); shown: root self + child folder + child file:
```xml
<?xml version="1.0" encoding="utf-8" ?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:getcontenttype>httpd/unix-directory</D:getcontenttype><D:getetag>&quot;abc&quot;</D:getetag><x1:lastmodified xmlns:x1="SAR:">X</x1:lastmodified><x2:executable xmlns:x2="http://apache.org/dav/props/">F</x2:executable><x3:Win32FileAttributes xmlns:x3="urn:schemas-microsoft-com:">00000030</x3:Win32FileAttributes><D:quota-available-bytes>100</D:quota-available-bytes><D:quota-used-bytes>5</D:quota-used-bytes><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response><D:response><D:href>/a%20b/</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:displayname>a b</D:displayname><D:getlastmodified>X</D:getlastmodified><D:getcontentlength>0</D:getcontentlength><D:getcontenttype>httpd/unix-directory</D:getcontenttype><D:getetag>&quot;abc&quot;</D:getetag><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response><D:response><D:href>/a%20b/f.txt</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:resourcetype/><D:getetag>&quot;abc&quot;</D:getetag><D:displayname>f &amp; &lt;x&gt;.txt</D:displayname><D:getcontenttype>text/plain</D:getcontenttype><D:getlastmodified>Mon, 01 Jan 2024 00:00:00 GMT</D:getlastmodified><D:getcontentlength>12</D:getcontentlength></D:prop></D:propstat></D:response></D:multistatus>
```
Edge cases:
- Self `D:href` = the request path as received (decoded, re-encoded) — **no trailing slash is added** when the client asks for a folder without one (children hrefs are still built with `path.posix.join`, which is correct either way).
- A folder with no children at Depth 1 → just the self response.
- Child ETags are computed from the listing rows (`createdAt/updatedAt/creationTime/modificationTime` from the listing), child file size via `parseFileSize`.
- A whole folder listing is materialized in memory before responding.

### 5.3 GET — `cli/src/webdav/handlers/GET.handler.ts`

1. `getDriveFileFromResource(resource.url)` — **file lookup only**, regardless of trailing slash. Not found (incl. folders) → 404 `Resource not found on Internxt Drive at <url>, if trying to access a folder use PROPFIND instead.` There is no directory listing / HTML index.
2. `getAuthDetails()` for `user`.
3. Headers always set: `Content-Type: application/octet-stream` (never the real mime type), `Accept-Ranges: bytes`, `ETag: <§4.3>`. No `Last-Modified`, no `Content-Disposition`.
4. `fileSize = driveFile.size ?? 0`.
   - **Empty file (size 0)**: `Content-length: 0`, status 200, end. `Range` ignored. No network call.
   - **Non-empty**:
     - `NetworkUtils.parseRangeHeader({range: req.headers['range'], totalFileSize})` (`network.utils.ts:82-114`, `range-parser` without `combine`):
       - no header → no range.
       - >1 range → `BadRequestError` **400** "Multi Range-Requests functionality is not implemented. {…}"
       - unsatisfiable (`-1`) → **416** "Unsatisfiable Range-Request. …" and header `Content-Range: bytes */<size>`
       - malformed (`-2`) → **400** "Malformed Range-Request. …"
       - unit other than `bytes` → **400** `Unkwnown Range-Request type "<type>"…`
       - valid single range → `{range: <raw header string>, rangeSize: end-start+1, totalFileSize, parsed: {start,end}}` (end clamped to size-1; suffix `bytes=-500` and open `bytes=100-` supported — executed).
     - Range → `Content-Range: bytes <start>-<end>/<size>`, `Content-length: <rangeSize>`, status **206**; else `Content-length: <size>`, status **200**.
     - `!driveFile.fileId` → `NotValidFileIdError` (plain Error → 500).
     - `CLIUtils.prepareNetwork(user)` (`cli.utils.ts:312-329`): bucket = `user.bucket`, network creds `user = user.bridgeUser`, `pass = user.userId`, mnemonic = `user.mnemonic`; network Basic auth = `bridgeUser : sha256hex(userId)` (`network.utils.ts:12-17`).
     - `networkFacade.downloadToStream(driveFile.bucket, mnemonic, fileId, contentLength, writable, rangeOptions)` (`cli/src/services/network/network-facade.service.ts:44-112`) → SDK `NetworkDownload.downloadFile` (`sdk/src/network/download.ts:21-74`):
       1. **`GET {NETWORK_URL}/buckets/{bucketId}/files/{fileId}/info`** (`sdk/src/network/index.ts:199-210`) → `{index, shards[], version, size}`; `version` missing/1 → `FileVersionOneError`.
       2. `iv = hex(index)[0..16 bytes]`; `key = GenerateFileKey(mnemonic, bucketId, index)` (inxt-js).
       3. For each shard (sorted by index): `axios.get(shard.url, {responseType:'stream', headers:{ range: <raw client Range header> }})` (`download.service.ts`). **The client's Range header string is forwarded verbatim to the storage URL** (ranged ciphertext fetch). With a range and >1 shard → `Error('Multi-Part Download with Range-Requests is not implemented')`.
       4. Decrypt (`crypto.service.ts:116-161`): AES-256-CTR. For a range with `start > 0`: counter IV = `iv + floor(start/16)` (128-bit big-endian add), then `decipher.update(Buffer.alloc(start % 16))` to discard the intra-block offset; ciphertext offset == plaintext offset (CTR, no header). Stream piped to the HTTP response.
     - Writable sink does `res.write(chunk)` (return value ignored → **no backpressure**) and `res.end()` on close.
5. Errors after the status line/headers are prepared but before bytes are flushed go to the error middleware (XML error body); errors mid-stream cannot change the status (INFERRED).

Not supported: `If-Range`, conditional GET (never 304), multi-range (400), gzip.

### 5.4 HEAD — `cli/src/webdav/handlers/HEAD.handler.ts`

1. `getDriveItemFromResource(resource)` — **file or folder** (unlike GET). Not found → 404.
2. `ETag` header always.
3. File: range parsed against `driveItem.size` exactly like GET (416 sets `Content-Range: bytes */<size>`); `Content-Type: application/octet-stream`, `Accept-Ranges: bytes`, optional `Content-Range`, `Content-length: <size or rangeSize>`; status **206 if Range else 200**. Unlike GET, an **empty file + Range header → 416** (range-parser on size 0 returns -1).
4. Folder: status 200 with only `ETag` (no content-type/length set by the handler).
5. No network (bridge) call.

### 5.5 PUT — `cli/src/webdav/handlers/PUT.handler.ts`

1. `contentLength = Number(req.headers['content-length'])`; falsy/NaN/≤0 → `0` (`:18-21`). **`Content-Length` is the only size source**: a `Transfer-Encoding: chunked` upload without Content-Length is treated as a 0-byte file (body ignored, empty file created).
2. `UploadUtils.checkUploadSizeLimits(contentLength)` (`cli/src/utils/upload.utils.ts:8-23`): **`GET /files/limits`** (cached 15 min) → if `maxUploadFileSize` set and exceeded → `Error('File is too big (<size> exceeds account upload limit of <limit>)')`; if size > 100 GiB → `Error('File is too big (more than 100 GB)')`. Plain `Error` → **500** (not 413/507); since the body is unread, the connection is destroyed.
3. Parent: `getDriveFolderItemFromPath(resource.parentPath) ?? createParentPathOrThrow(parentPath)` (§4.4; 409 only when `createFullPath=false`).
4. Existing item: `getDriveItemFromResource(resource)` (file-then-folder, or folder-only when the URL ends in `/`). If it exists with `status === 'EXISTS'`: folder → `ConflictError` **409** 'A folder exists on the cloud with the same name'; file → `isReplacement = true`.
5. `getAuthDetails()`; `fileType = path.ext.replace('.','')`.
6. `UploadUtils.prepareUploadStreams(req, fileType, contentLength)`: if thumbnailable (extension in `jpg, jpeg, png, webp, gif, tif, tiff`, case-insensitive, and `0 < size ≤ 128 MiB`; `thumbnail.utils.ts`) the request is piped through a `BufferStream` that **keeps a full copy of the file in memory** for the thumbnail; otherwise the raw request stream is used.
7. `prepareNetwork(user)` → `{networkFacade, bucket}`.
8. If `contentLength > 0`: `fileId = await networkFacade.uploadFile({from: fileStream, size: contentLength, bucketId: bucket, progressCallback, abortSignal})` → `checkUploadSizeLimits` again → `@internxt/inxt-js` `Environment.upload(bucketId, {source, fileSize, progressCallback, abortSignal})` (encrypt AES-256-CTR + upload to the network: `POST /v2/buckets/{bucket}/files/start?multiparts=N`, presigned PUT(s), `POST /v2/buckets/{bucket}/files/finish` — see [03-transfers-file-encryption.md](03-transfers-file-encryption.md) §3). Progress is logged per callback (`[PUT] Upload progress for file <name>: NN.NN%`).
   - QUIRK: the `res.on('close')` abort hook is registered **after** `await uploadFile` returns (`:79-93`), so a client disconnect during upload never triggers `abortable.abort()`.
   - If `contentLength === 0`: nothing is uploaded, `fileId` stays `undefined`.
9. Drive entry, payload `{ plainName: path.name, type: fileType, size: contentLength, folderUuid: parent.uuid, fileId, bucket, encryptVersion: '03-aes' (EncryptionVersion.Aes03) }` (`:101-109`):
   - Existing file → **`PUT /files/{uuid}`** body `{ fileId: payload.fileId ?? '', size }` (`replaceFile`, `drive-file.service.ts:33-57`; SDK `index.ts:857-859`) — in-place replace keeping uuid/name (server-side versioning semantics are the backend's). On failure (unless client-version-unsupported): log warn `[PUT] File replace failed for '<url>', falling back to delete and create: …`, then `deleteOrTrashItem(existing)` (§4.5) and **`POST /files`** with the full payload.
   - New file → **`POST /files`** with the full payload (`createFileEntryByUuid`, SDK `:520-522`).
   - No `modificationTime`/`creationTime` is sent (client mtime headers such as `X-OC-Mtime` are ignored).
10. Upsert sqlite cache `{uuid: file.uuid, path: resource.url, type:'file', createdAt: file.createdAt, updatedAt: now}`.
11. Thumbnail, best effort (`thumbnail.service.ts`): only if a buffer was captured and size>0; `sharp` (optional dep; skipped if not loadable) resize to fit inside 300×300, PNG quality 100 → network upload of the PNG to the same bucket → **`POST /files/thumbnail`** `{fileUuid, maxWidth:300, maxHeight:300, type:'png', size, bucketId, bucketFile, encryptVersion:'03-aes'}`; 30 s timeout; errors only reported to the CLI log. **Awaited before the response is sent.**
12. Response: header `ETag: <etag of the returned file item>`; status **204 if replacement, else 201**; empty body. No `Location` header.

Edge cases:
- Empty file: creates an entry with `size: 0` and no `fileId` (201/204), no network call.
- PUT to a path ending in `/` (e.g. `/a/b/`): only the folder lookup runs; if no such folder, a **file** named `b` is created in `/a/` (INFERRED from `path.parse`).
- `Content-Range` on PUT (partial upload) is not handled — body is stored as a whole file.
- Whole upload is streamed (except the in-memory thumbnail copy for images ≤128 MiB).

### 5.6 MKCOL — `cli/src/webdav/handlers/MKCOL.handler.ts` (+ §3.5 middleware)

1. Middleware: Content-Type present and not exactly `application/xml`/`text/xml` → 415; non-empty parsed body → 415.
2. Parent: `getDriveFolderItemFromPath(parentPath) ?? createParentPathOrThrow(parentPath)` — with default `createFullPath=true` missing ancestors are created (no 409).
3. `getDriveFolderFromResource(resource.url)` — exists → `MethodNotAllowed` **405** 'Folder already exists'. (Only a folder lookup: an existing *file* with the same name is not detected here.)
4. `createFolder({folderName: resource.path.base, parentFolderUuid})` → **`POST /folders`** `{plainName, parentFolderUuid}` + 500 ms sleep; an already-exists error (message contains "already exists" or status 409) → 405 'Folder already exists'.
5. Upsert sqlite cache `{uuid, path: resource.url, type:'folder', createdAt, updatedAt: now}`.
6. Another **500 ms sleep** (`:55`) — total ≥ 1 s artificial delay per MKCOL.
7. Response **201** with body `<?xml version="1.0" encoding="utf-8" ?><D:multistatus xmlns:D="DAV:"></D:multistatus>` (no explicit Content-Type → Express default `text/html; charset=utf-8`).

Works with or without trailing slash (`path.parse('/a/b/').base === 'b'`).

### 5.7 DELETE — `cli/src/webdav/handlers/DELETE.handler.ts`

`getDriveItemFromResource` → not found → 404 `Resource not found on Internxt Drive at <url>`; else `deleteOrTrashItem` (§4.5: **trash by default**, permanent only with `deleteFilesPermanently`); response **204**, empty body. Folders are trashed/deleted as one item (recursive server-side). No `Depth` handling, no 207. Deleting `/` is not special-cased (the request would be sent for the root folder uuid — backend behaviour UNVERIFIED).

### 5.8 MOVE — `cli/src/webdav/handlers/MOVE.handler.ts`

1. Headers used: `Destination` (required), `Overwrite` (default `T`). `Depth`, `If`, lock tokens ignored.
2. Missing `Destination` → `NotFoundError` **404** '[MOVE] Destination folder not received' (not 400).
3. `destinationPath = removeHostFromURL(destination)` (host/scheme ignored entirely — not compared to the server's own); `destinationResource = getRequestedResource(destinationPath)` (decoded).
4. Source: `getDriveItemFromResource(resource)`; missing → 404.
5. Destination item: `getDriveItemFromResource(destinationResource)`. If it exists **and has a different uuid** than the source: `Overwrite` (case-insensitive) `F` → `PreconditionFailedError` **412** `Destination '<url>' already exists`; otherwise `deleteOrTrashItem(destination)` (trash by default) and `isOverwrite = true`.
6. Branch on `destinationResource.path.dir === resource.path.dir` (string compare of `path.parse(...).dir`):
   - **Same dir → rename only**:
     - folder: **`PUT /folders/{uuid}/meta`** `{ plainName: destinationResource.name }` (SDK `:163-175`)
     - file: **`PUT /files/{uuid}/meta`** `{ plainName: dest.path.name, type: dest.path.ext.replace('.','') }` (SDK `:587-597`) — type `''` when no extension.
   - **Different dir → move (and rename in the same call)**: destination parent = `getDriveFolderItemFromPath(dest.parentPath) ?? createParentPathOrThrow(dest.parentPath)` (auto-creates by default; 409 if `createFullPath=false`), then
     - folder: **`PATCH /folders/{uuid}`** `{ destinationFolder: <parent uuid>, name: destinationResource.name }` (SDK `:136-138`)
     - file: **`PATCH /files/{uuid}`** `{ destinationFolder: <parent uuid>, name: dest.path.name, type: <ext> }` (SDK `:631-633`)
7. sqlite cache: delete row by source uuid, insert `{uuid, path: destinationResource.url, type, createdAt: original.createdAt, updatedAt: now}`. Cached rows of a moved folder's descendants are NOT rewritten.
8. Response: **204 if a destination was overwritten, else 201**; empty body.

Edge cases: source == destination item (same uuid, e.g. case-only/no-op) → no delete, proceeds to rename with the same name. Moving a folder into its own subtree / root moves are not guarded (backend decides).

### 5.9 COPY — `cli/src/webdav/handlers/COPY.handler.ts`

Always throws `NotImplementedError('COPY is not implemented yet.')` → **501** with the error XML. No Drive calls.

### 5.10 PROPPATCH — `cli/src/webdav/handlers/PROPPATCH.handler.ts`

1. `getDriveItemFromResource`; missing → 404.
2. Parse body (only if it is a non-empty string, i.e. Content-Type was `application/xml`/`text/xml`) with fast-xml-parser `{ignoreAttributes:false}`; root `D:propertyupdate` or `propertyupdate`; sections `D:set|set` and `D:remove|remove` (**only the literal prefix `D:` or no prefix is recognised**; repeated `set` elements parse as an array and are then not recognised — INFERRED); property names = keys of `D:prop|prop` not starting with `@_`, de-duplicated, in document order, **with their original prefixes verbatim**. Parse error → logged, empty list.
3. Nothing is ever stored. Response **207**, `Content-Type: application/xml; charset="utf-8"`, a single response with a single propstat rejecting every named property with 403:
```xml
<?xml version="1.0" encoding="utf-8" ?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/x</D:href><D:propstat><D:prop><Z:Win32LastModifiedTime/><foo/></D:prop><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat></D:response></D:multistatus>
```
   (here `D:prop` precedes `D:status`; echoed property elements are self-closing and their namespace prefixes are **not declared** in the response). With no recognised properties: `<D:propstat><D:prop/><D:status>HTTP/1.1 403 Forbidden</D:status></D:propstat>`.

### 5.11 LOCK — `cli/src/webdav/handlers/LOCK.handler.ts`

Fake locks; nothing is stored or enforced.
1. `lockToken = 'opaquelocktoken:' + randomUUID()` (new token on every call, including refreshes).
2. `depth = req.headers['depth'] ?? '0'`; `timeout = req.headers['timeout'] ?? 'Second-300'` (**client value echoed verbatim**, e.g. `Infinite, Second-4100000000`).
3. Owner: parse `req.body` (`{ignoreAttributes:false}`); only `parsed['D:lockinfo']['D:owner']` (literal `D:` prefix) is picked up and echoed as `D:owner`; any parse error (incl. `req.body` undefined → throws) is swallowed → no owner.
4. Existence: `getDriveItemFromResource(resource)` → **200** if the item exists, **201** if not (no lock-null resource / empty file is created). Lookup errors (503/502) propagate.
5. Headers: `Lock-Token: <opaquelocktoken:UUID>`, `Content-Type: application/xml; charset="utf-8"`.
6. Body (root `D:prop`; `lockroot` href is the **raw `req.url`** — still percent-encoded as received):
```xml
<?xml version="1.0" encoding="utf-8" ?><D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>0</D:depth><D:timeout>Second-300</D:timeout><D:locktoken><D:href>opaquelocktoken:u</D:href></D:locktoken><D:lockroot><D:href>/x</D:href></D:lockroot><D:owner><D:href>http://me</D:href></D:owner></D:activelock></D:lockdiscovery></D:prop>
```
   Always `write` + `exclusive` regardless of the request; attributes inside owner are dropped.

### 5.12 UNLOCK — `cli/src/webdav/handlers/UNLOCK.handler.ts`

Logs `Lock-Token` (or `unknown`); always **204**, no validation, no Drive calls.

---

## 6. Local database / caches

### 6.1 SQLite path cache — `cli/src/services/database/**`

- Engine: TypeORM `DataSource` type `better-sqlite3`, file `~/.internxt-cli/internxt-cli-drive.db`, `synchronize: true`, `logging: false` (`database.service.ts:13-30`). In `NODE_ENV === 'test'`: in-memory `sqljs`.
- Journal: `PRAGMA journal_mode = WAL` by default, or `DELETE` when env `INXT_SQLITE_JOURNAL_MODE=DELETE` (other values warn and use WAL); in WAL also `PRAGMA journal_size_limit = 16777216` (`:32-54`).
- Schema — single table `drive_item` (`drive-item.model.ts`):

| Column | Type | Notes |
|---|---|---|
| `uuid` | varchar NOT NULL | PRIMARY KEY |
| `path` | varchar NOT NULL | indexed (non-unique `@Index()`); the decoded WebDAV path exactly as used in requests/listings (folders from listings end with `/`) |
| `type` | varchar NOT NULL | `'file'` \| `'folder'` |
| `createdAt` | varchar NOT NULL | Date |
| `updatedAt` | varchar NOT NULL | Date (set to "now" on each write; never used for expiry) |

- **It stores only path → uuid/type mappings. No metadata, no sizes, no listings, no content.** There is no TTL.
- Lifecycle: **wiped on every WebDAV server start** (`index.ts:18-19`: `initialize()` then `clear()` = `synchronize(true)` drop+recreate). The `auth_check` prerun hook also calls `initialize()` for normal CLI commands (shares the same file).
- Repository (`drive-item.repository.ts`), every method swallows errors (`ErrorUtils.report` → cli error log) so cache failures never fail a request:
  - `createOrUpdate(items)`: finds existing rows by `uuid IN (...) OR path IN (...)`; an item matching by uuid **or by path** updates that row (including changing its primary key when the path is reused by a new uuid), else insert; in one transaction.
  - `getByPath(path, type?)`: queries both `path` and its trailing-slash variant (`/a` ↔ `/a/`; no variant for `/`), optional type filter; ranks exact-path matches first, and `file` before `folder` on ties.
  - `delete(uuids)`, `getByUuid`, `updateByUuid`, `getAll` (last three unused by WebDAV handlers).
- Writers: PROPFIND children (bulk), successful by-path/by-uuid lookups, PUT, MKCOL, MOVE (delete+insert). Removers: `deleteOrTrashItem`, MOVE, and by-uuid lookups that return 404.
- **Is it used in 1.6.13? Yes, actively**, for two things only: (1) turning a path lookup into `GET /files/{uuid}/meta` / `GET folders/{uuid}/meta` instead of the by-path endpoints; (2) choosing whether to try file or folder first for slash-less URLs. Metadata itself is always fetched fresh from the API.
- QUIRK (INFERRED): the by-uuid fast path never validates that the item still lives at the cached path. After an item is moved/renamed outside this server (or is a descendant of a folder moved via WebDAV MOVE), the old path keeps resolving to the item while its uuid still `EXISTS`, until the server restarts.

### 6.2 In-process `CacheService` — `cli/src/services/cache.service.ts`

`Map` with per-entry TTL, default **15 minutes**; keys: `usage:fetchUsage`, `usage:fetchSpaceLimit`, `usage:fetchLimits`, `auth:details`, `webdav:config`. Lazy expiry on `get`. Not shared between the CLI process and the pm2 server process. Quota in root PROPFIND and upload-size limits can therefore be up to 15 min stale.

---

## 7. Consolidated table: WebDAV method → backend calls

Drive base = `DRIVE_NEW_API_URL` (default `https://gateway.internxt.com/drive`); Network base = `NETWORK_URL` (default `https://gateway.internxt.com/network`). "Resolve(X)" = §4.2: per lookup either `GET /files/{uuid}/meta` / `GET /folders/{uuid}/meta` (cached uuid) or `GET /files/meta?path=` / `GET /folders/meta?path=`; slash-less paths may issue both a file and a folder lookup. "EnsureParent" = resolve parent folder; if missing and `createFullPath`: per segment resolve + `POST /folders` (+ `POST /folders/content/{uuid}/folders/existence` on conflict).

| WebDAV | Backend HTTP calls (in order) | Success | Notable failures |
|---|---|---|---|
| (any, first request / every 15 min) | `GET /users/cli/refresh` only if token is in refresh window | | 401 XML + `WWW-Authenticate` |
| (background, every 5 min; file-cached 6 h) | `GET /clients/compatibility` | | all requests 403 when `unsupported` |
| OPTIONS | none | 200 | |
| PROPFIND file | Resolve(item) | 207 | 404 |
| PROPFIND folder Depth 0 | Resolve(folder) [+ root only: `GET /users/usage`, `GET /users/limit` (15-min cache)] | 207 | 404 |
| PROPFIND folder Depth ≠ 0 | Resolve(folder) [+ root usage/limit] + `GET /folders/v2/content/{uuid}/folders?limit=1000&order=ASC[&cursor]` ∥ `GET /folders/v2/content/{uuid}/files?limit=1000&order=ASC[&cursor]` (paged) | 207 | 404 |
| GET | Resolve(file only) → Network `GET /buckets/{bucket}/files/{fileId}/info` → `GET <shard url>` (with client's `Range` verbatim) | 200 / 206 | 404, 400 (multi/malformed range), 416 |
| HEAD | Resolve(item) | 200 / 206 | 404, 400, 416 |
| PUT | `GET /files/limits` (15-min cache) → EnsureParent → Resolve(item) → [size>0: inxt-js network upload] → `PUT /files/{uuid}` `{fileId,size}` (existing; on failure: trash/delete + `POST /files`) or `POST /files` (new) → [image: network upload + `POST /files/thumbnail`] | 201 new / 204 replaced | 409 (folder with same name; missing parent when `createFullPath=false`), 500 (too big) |
| MKCOL | EnsureParent → Resolve(folder) → `POST /folders` `{plainName,parentFolderUuid}` | 201 | 405 exists, 415 body/content-type, 409 parent (`createFullPath=false`) |
| DELETE | Resolve(item) → `POST /storage/trash/add` `{items:[{type,uuid}]}` (default) or `DELETE /files/{uuid}` / `DELETE /folders/{uuid}` (`deleteFilesPermanently`) | 204 | 404 |
| MOVE (same dir) | Resolve(src) → Resolve(dst) → [dst exists: trash/delete dst] → `PUT /folders/{uuid}/meta` `{plainName}` or `PUT /files/{uuid}/meta` `{plainName,type}` | 201 / 204 (overwrote) | 404 (no src / no Destination header), 412 (`Overwrite: F`) |
| MOVE (other dir) | Resolve(src) → Resolve(dst) → [trash/delete dst] → EnsureParent(dst) → `PATCH /folders/{uuid}` `{destinationFolder,name}` or `PATCH /files/{uuid}` `{destinationFolder,name,type}` | 201 / 204 | 404, 412, 409 |
| COPY | none | — | always 501 |
| PROPPATCH | Resolve(item) | 207 (all props 403) | 404 |
| LOCK | Resolve(item) | 200 exists / 201 not | |
| UNLOCK | none | 204 | |

SDK citations (`sdk/src/drive/storage/index.ts`): `getFolderByPath` 933-936; `getFileByPath` 944-947; `getFolderMeta` 813-828; `getFile` 240-251; `getFolderFoldersByUuidWithCursor` 412-423; `getFolderFilesByUuidWithCursor` 391-402; `createFolderByUuid` 103-114; `checkDuplicatedFolders` 914-925; `updateFolderNameWithUUID` 163-175; `updateFileMetaByUUID` 587-597; `moveFolderByUuid` 136-138; `moveFileByUuid` 631-633; `replaceFile` 857-859; `createFileEntryByUuid` 520-522; `createThumbnailEntryWithUUID` 528-539; `addItemsToTrash` 667-675; `deleteFileByUuid` 605-607; `deleteFolderByUuid` 474-476; `spaceUsageV2` 703-705; `spaceLimitV2` 718-720; `getFileVersionLimits` 990-992. `sdk/src/drive/users/index.ts:85-89` `refreshUserCredentials`. `sdk/src/network/index.ts:199-210` download links.

---

## 8. Docker runtime

### 8.1 Image — `cli/Dockerfile`

`FROM node:24-bookworm-slim`; installs `jq`; `ENV INXT_RUNTIME=docker`; `WORKDIR /app`; copies repo, `.env.template → .env`, `.npmrc.template → .npmrc`; `npm install`, `npm approve-scripts --all`, `npm rebuild`, `npm run build`; `rm -rf /root/.cache/internxt-cli`; symlink `/app/bin/run.js → /usr/local/bin/internxt`; `ENTRYPOINT ["/app/docker/entrypoint.sh"]`; `HEALTHCHECK --interval=120s --timeout=30s --start-period=60s --retries=3 CMD /app/docker/health_check.sh`. No `EXPOSE`, no `VOLUME`, no `USER` (runs as root; data in `/root/.internxt-cli`). Published as `internxt/webdav:latest` and `internxt/webdav:<tag>`, platforms `linux/amd64,linux/arm64` (`cli/.github/workflows/publish-docker-image.yml:58-61`). There is no docker-compose file in the repo.

### 8.2 Environment variables

| Var | Used by | Effect |
|---|---|---|
| `INXT_USER` (required) | entrypoint, health check; also oclif env for `login-legacy --email/-e` | exit 1 with "Error: INXT_USER and INXT_PASSWORD environment variables must be set." if either is empty |
| `INXT_PASSWORD` (required) | entrypoint; oclif env for `login-legacy --password/-p` | |
| `INXT_OTPTOKEN` | entrypoint → `-t=…` (TOTP secret; takes precedence) | oclif env for `login-legacy -t` |
| `INXT_TWOFACTORCODE` | entrypoint → `-w=…` (one-time 6-digit code; only if no OTP token) | oclif env for `login-legacy -w` |
| `WEBDAV_PORT` | entrypoint → `webdav-config -p=…` | default 3005 |
| `WEBDAV_PROTOCOL` | entrypoint, lowercased: `http` → `-h`; `https` → `-s`; anything else → flag omitted (keeps stored/default `https`) | |
| `WEBDAV_CUSTOM_AUTH` | lowercased `true`/`1`/`yes`/`y` → `--customAuth -u=$WEBDAV_USERNAME -w=$WEBDAV_PASSWORD` | requires both below, else exit 1 "Error: WEBDAV_USERNAME and WEBDAV_PASSWORD must be set when WEBDAV_CUSTOM_AUTH is enabled." |
| `WEBDAV_USERNAME`, `WEBDAV_PASSWORD` | custom Basic auth credentials | |
| `WEBDAV_DELETE_FILES_PERMANENTLY` | `true`/`1`/`yes`/`y` → `-d` (prints a WARNING) | |
| `WEBDAV_KEEPALIVE_ENABLED` | unset/empty or `true`/`1`/`yes`/`y` → `AUTO_HEAL=true`; else false | see loop |
| `INXT_RUNTIME=docker` | set by Dockerfile | changes update instructions / restart hint text (`update.utils.ts:9-17`) |
| `INXT_SKIP_VERSION_CHECK` | CLI + server | disables client-compatibility check |
| `INXT_SQLITE_JOURNAL_MODE` | DB | `WAL` (default) / `DELETE` |
| `INXT_NONINTERACTIVE`, `INXT_DEBUG` | common flags | |

Not configurable via env in the entrypoint: host (always `0.0.0.0`), timeout, createFullPath (no `WEBDAV_TIMEOUT` / `WEBDAV_CREATE_FULL_PATH` handling exists). Disabling a setting via env is also impossible (`--no-customAuth` / `--no-deleteFilesPermanently` are never passed), so values persist in the config file if `/root/.internxt-cli` is a volume.

### 8.3 Entrypoint flow — `cli/docker/entrypoint.sh` (`#!/bin/sh`, `set -e`)

1. `echo "[entrypoint] $(internxt --version …)"`.
2. Require `INXT_USER` and `INXT_PASSWORD`.
3. `LOGIN_ARGS="-x -e=$INXT_USER -p=$INXT_PASSWORD"` + `-t=$INXT_OTPTOKEN` ("Using 2FA secret token") or else `-w=$INXT_TWOFACTORCODE` ("Using 2FA code"). (Unquoted expansion: values with spaces break.)
4. `internxt login-legacy $LOGIN_ARGS` — **always performs a fresh legacy (password) login on container start**; failure aborts (set -e).
5. `WEBDAV_ARGS="-l=0.0.0.0"` + options from the table → `internxt webdav-config $WEBDAV_ARGS`.
6. `internxt webdav enable` (pm2 daemon + server inside the container).
7. `mkdir -p /root/.internxt-cli/logs; touch …/internxt-webdav-combined.log; tail -f …/internxt-webdav-combined.log &` — the server's JSON log is the container stdout.
8. `set +e`; keep-alive loop as PID 1, every **30 s** (`KEEPALIVE_INTERVAL=30`):
   - `session_alive`: `internxt whoami --json` → `.login.user.email` lowercased equals `INXT_USER` lowercased. (whoami itself refreshes the token when in the refresh window and clears credentials when expired.)
   - not alive and whoami JSON has `.code == "CLIENT_VERSION_UNSUPPORTED"` → log `[keepalive] ERROR: <message>` once; if `AUTO_HEAL=false` exit 1.
   - not alive otherwise: if `AUTO_HEAL=false` → `[keepalive] ERROR: Session expired and WEBDAV_KEEPALIVE_ENABLED=false (auto-renewal disabled). Stopping container so it can be restarted.` exit 1. Else `[keepalive] Session expired. Re-authenticating...` → `internxt login-legacy $LOGIN_ARGS --json`; on success `internxt webdav enable` (restarts server) → `[keepalive] Session restored.`; failures logged and retried next tick. (With `INXT_TWOFACTORCODE` a re-login reuses the stale one-time code and will fail — INFERRED; `INXT_OTPTOKEN` is needed for unattended 2FA.)
   - then `webdav_online`: `internxt webdav status --json` → last space-separated word of `.message` must be `online`; if not: `AUTO_HEAL=false` → exit 1 ("WebDAV server is not online …"); else `[keepalive] WebDAV server is not online. Re-enabling...` → `internxt webdav enable`.

### 8.4 Health check — `cli/docker/health_check.sh`

Passes (exit 0, "Healthcheck passed. User: …, WebDAV status: online") iff `internxt whoami --json` → `.login.user.email` (lowercased) equals `$INXT_USER` (lowercased) **and** the last word of `internxt webdav status --json` `.message` is `online`. Otherwise exit 1 with "Healthcheck failed. Expected user: …, got: …. WebDAV status: …". It checks the pm2 process state, **not** the HTTP port.

This makes the `--json` contracts load-bearing: `whoami --json` → `{success, message, login: {user: {email, …}, token}}` (`cli/src/commands/whoami.ts:49`), and `webdav status --json` → `message` ending in the status word.

---

## 9. Notable behaviours

1. **No auth by default.** Without `customAuth`, the server accepts every request; default bind is `127.0.0.1` but docker binds `0.0.0.0`. Custom auth = single user/password, Basic only, plain-text stored, password split on first `:`.
2. **401 for backend-session problems** with `WWW-Authenticate: Basic realm="Internxt WebDAV"` (even when custom auth is off); the 401 XML bodies from both auth middlewares have no explicit Content-Type.
3. **Default protocol is HTTPS with a self-signed cert** (CN + dNSName SAN = configured host, RSA-2048/SHA-256, 365 days, regenerated only when missing/expired); default port `3005`, config values are strings.
4. Error body is always `D:error` > `D:responsedescription` (not an RFC 4918 precondition element); `Content-Type: application/xml; charset="utf-8"` (with the quotes).
5. Error status translation: API 401/403 → **502**; API 408/425/429/5xx or no response → **503 + `Retry-After: 5`**; lookup 400/414/422 → 404; unknown → 500; other API 4xx pass through (e.g. backend 409 on create surfaces as 409).
6. **Trailing slash decides lookup type**: `…/` = folder only; no slash = file first then folder (2 API calls on a miss), cached type flips the order. GET never serves folders (404).
7. PROPFIND ignores the request body (fixed allprop set), treats any Depth other than `0` as `1`, puts `D:status` before `D:prop`, and returns a different (WinXP/Apache-style `x1:/x2:/x3:` + quota, no displayname/getlastmodified) property set for `/`. Folder `getlastmodified` uses `updatedAt`, file uses `modificationTime`. No `creationdate`. File-only PROPFIND emits `<D:resourcetype></D:resourcetype>`, folder listings emit `<D:resourcetype/>`.
8. ETag = quoted sha256 of `uuid|size|createdAt|updatedAt|creationTime|modificationTime` (ms epochs; `-` for folder size) — metadata-based, not content-based.
9. GET always `application/octet-stream`; single byte range only (multi-range → 400, not a full 200); 416 carries `Content-Range: bytes */size`; empty files ignore Range on GET but 416 on HEAD; the client's Range header is forwarded verbatim to the storage shard URL and decrypted with an offset CTR IV; ranged download of multi-shard files fails.
10. PUT requires `Content-Length` (chunked without it ⇒ empty file); replace of an existing file is in-place via `PUT /files/{uuid}` `{fileId,size}` with fallback trash+create; 201 new / 204 replaced; returns `ETag`; oversize → 500; image uploads ≤128 MiB are buffered fully in RAM for thumbnails and the thumbnail is generated/uploaded before the response; no mtime preservation.
11. `createFullPath` (default **true**) auto-creates missing ancestors for PUT, MKCOL and MOVE destinations instead of 409.
12. MKCOL: 405 if folder exists; 415 for any body or a Content-Type that isn't exactly `application/xml`/`text/xml`; ≥1 s of deliberate sleeps; 201 with an empty `D:multistatus` body.
13. DELETE = **move to trash** by default (204); permanent only with `deleteFilesPermanently`. Same policy is applied to MOVE-overwrite targets and the PUT replace fallback.
14. MOVE: missing `Destination` → 404; destination host ignored; same parent dir → rename (`PUT …/meta`), else move+rename in one `PATCH`; 201, or 204 when an existing destination was trashed first; `Overwrite: F` → 412. `Destination` given as an absolute path without scheme/host appears to throw → 500 (INFERRED).
15. COPY → 501 (and not in `Allow`). `DAV: 1, 2, ordered-collections` is advertised although locks are fake: LOCK always grants a fresh exclusive write lock (200 existing / 201 missing, nothing created), UNLOCK always 204, tokens never checked. PROPPATCH always 207 with every property `403 Forbidden`.
16. File name ↔ (plainName, type) split is `path.parse`: last extension only; `file.` loses its dot; dotfiles have empty type. Listing recombines as `plainName.type` when type is truthy.
17. URL handling: full-URL `decodeURIComponent` (so `%2F` splits paths; bad escapes → 500), query string not stripped, only `/./` collapsed; hrefs re-encoded with `encodeURIComponent` keeping `/`.
18. SQLite cache is path→uuid only, wiped at each server start, and can serve stale paths (see §6.1 quirk). In-process caches (auth, usage, limits, webdav config) live 15 minutes.
19. Server status reported by `webdav status`/health check is the pm2 process state (`online`, `offline`, `errored`, …), and the docker scripts parse the **last word of `message`** and `whoami --json`'s `.login.user.email`.
20. Client-version gate: once the API declares the CLI version unsupported, every WebDAV request returns 403 until the process is restarted.
21. No CORS, no `POST`, no `REPORT`, no directory HTML listing, no `If-*` conditional handling, no `Last-Modified` header on GET/HEAD.

## 10. Not verified

- pm2 defaults (`listen_timeout` value, autorestart limits, env/cwd inheritance of the started script) — UNVERIFIED beyond the cited `God.js` lines.
- inxt-js 3.3.6 upload internals (network endpoints, multipart thresholds, encryption) are documented in [03-transfers-file-encryption.md](03-transfers-file-encryption.md), not here.
- `@internxt/lib` `validateTokenAndCheckExpiration` thresholds for `REFRESH_REQUIRED` are documented in [01-auth-session-crypto.md](01-auth-session-crypto.md) §5.1.
- Exact Express-added headers on empty/short responses (auto `ETag`, `Content-Length`) and Node's `Expect: 100-continue` handling — not executed.
- Backend behaviour for edge requests (DELETE/MOVE of root, replaceFile versioning semantics, `PATCH` conflict codes) — server-side, not in these sources.
- Items marked INFERRED above (PUT with XML content-type, stale-path cache hits, absolute-path Destination → 500, repeated `<set>` in PROPPATCH) were derived by reading, not by running the server.
