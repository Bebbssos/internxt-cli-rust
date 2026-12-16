# Official Internxt CLI — auth, session, config, credentials storage, key/password crypto

Source of truth: CODE only. All paths are relative to `upstream/`.

## 0. Versions

Versions: `@internxt/cli` 1.6.13 with `@internxt/sdk` 1.29.1, `@internxt/inxt-js` 3.3.6 and `@internxt/lib` 1.5.2. See [README.md](README.md#versions-this-describes).

Other libraries in this document: `@oclif/core` 5.1.12, `@oclif/plugin-warn-if-update-available` 4.0.5, `openpgp` 6.3.2, `@dashlane/pqc-kem-kyber512-node` 1.0.0, `otpauth` 9.6.0, `bip39` 3.1.2, `hash-wasm` 4.13.0, `axios` 1.21.1 (`cli/package.json`).

---

## 1. Process bootstrap, env, constants

### 1.1 Entry (`cli/bin/run.js`)
1. `require('dotenv').config({ path: __dirname + '/../.env', quiet: true })` — loads the `.env` shipped **inside the npm package** (`cli/package.json:31-37` lists `.env` in `files`). dotenv does not override variables already present in the real environment, so every key below is overridable by exporting it.
2. Installs `process.on('unhandledRejection', reason => console.error('Unhandled rejection:', reason))` — unhandled rejections are logged, not fatal (`cli/bin/run.js:9-11`).
3. `oclif.execute({ development: false, dir: __dirname })`.
`cli/src/index.ts:1` only re-exports `run` from oclif. `bin/dev.js` is the same with ts-node and `development: true`.

### 1.2 `.env` values
The packaged `.env` (`cli/.env.template`) defines `DRIVE_WEB_URL` (`https://drive.internxt.com`), `DRIVE_NEW_API_URL` (`https://gateway.internxt.com/drive`), `NETWORK_URL` (`https://gateway.internxt.com/network`), and the constants `APP_CRYPTO_SECRET`, `APP_MAGIC_IV`, `APP_MAGIC_SALT` and `DESKTOP_HEADER`. The values of those four constants are not reproduced in these docs; read them from upstream's `.env.template`.
`ConfigKeys` (`cli/src/types/config.types.ts:1-11`) additionally declares `NODE_ENV` and `INXT_SQLITE_JOURNAL_MODE` (not in `.env`).
`ConfigService.get(key, throwIfNotFound = true)` reads `process.env[key]`; throws `Config key ${key} was not found in process.env` when empty/unset and `throwIfNotFound` (`cli/src/services/config.service.ts:32-36`).

### 1.3 All env vars touching this document
| Env var | Where | Effect |
|---|---|---|
| `DRIVE_WEB_URL` | `universal-link.service.ts:42,56` | web base for SSO login + redirect pages |
| `DRIVE_NEW_API_URL` | `sdk-manager.service.ts:68,78,88`; `client-compatibility.service.ts:84` | base URL of ALL drive/auth/users calls |
| `NETWORK_URL` | `sdk-manager.service.ts:123`, `cli.utils.ts:323` | bridge/network (see 03-transfers-file-encryption.md) |
| `APP_CRYPTO_SECRET` | `crypto.service.ts:56,66` | key for credentials file + salt/hash wrapping |
| `APP_MAGIC_IV`, `APP_MAGIC_SALT` | `crypto.utils.ts:5-7` | fixed IV/salt for encrypting generated PGP private key |
| `DESKTOP_HEADER` | `sdk-manager.service.ts:62` | sent as `x-internxt-desktop-header` on every request |
| `INXT_USER` / `INXT_PASSWORD` / `INXT_TWOFACTORCODE` / `INXT_OTPTOKEN` | `login-legacy.ts:23,30,37,45` | flag env fallbacks for `login-legacy` only |
| `INXT_LOGIN_SERVER_PORT` | `login.ts:20` | `login --port` fallback |
| `INXT_NONINTERACTIVE`, `INXT_DEBUG` | `cli.utils.ts:90,98` | common boolean flags; oclif truthy set = `1,true,y,yes` (case-insens., `@oclif/core/lib/util/util.js:83-85`) |
| `INXT_SKIP_VERSION_CHECK` | `client-compatibility.service.ts:79-82` | any non-empty value other than `0`/`false` (trim, lowercase) skips the compatibility check |
| `INXT_RUNTIME` | `update.utils.ts:9`, `package.json:116` | `docker` changes update instructions text |
| `NODE_ENV` | `logger.utils.ts:61,69` | if `!== 'production'` winston ALSO logs to console (see quirks) |
| `INTERNXT_CONTENT_TYPE=json` | oclif `jsonEnabled()` (`@oclif/core/lib/command.js:235-249`) | same as `--json` (oclif scoped env var; UNVERIFIED exact prefix, derived from bin name `internxt`) |
| `INTERNXT_SKIP_NEW_VERSION_CHECK`, `INTERNXT_FORCE_VERSION_CACHE_UPDATE` | warn-if-update plugin (`check-update.js:71,110,112`) | npm update notifier (prefix UNVERIFIED as above) |

### 1.4 Paths (`cli/src/constants/configs.ts:1-17`)
| Constant | Value | Slice |
|---|---|---|
| `INTERNXT_CLI_DATA_DIR` | `~/.internxt-cli` (`os.homedir()`) | this |
| `CREDENTIALS_FILE` | `~/.internxt-cli/.inxtcli` (+ transient `.inxtcli.tmp`) | this |
| `CLIENT_COMPATIBILITY_CACHE_FILE` | `~/.internxt-cli/client-compatibility.json` | this |
| `INTERNXT_CLI_LOGS_DIR` | `~/.internxt-cli/logs` | this (logs cmd) |
| `DRIVE_SQLITE_FILE` | `~/.internxt-cli/internxt-cli-drive.db` | other (drive cache/webdav) |
| `WEBDAV_SSL_CERTS_DIR` | `~/.internxt-cli/certs` (`cert.crt` used by add-cert) | webdav |
| `WEBDAV_CONFIGS_FILE` | `~/.internxt-cli/config.webdav.inxt` (plain JSON, + `.tmp`) | webdav |
oclif's own dirs (`dirname: internxt-cli`, `package.json:105`) hold the update-notifier cache files `version` and `last-warning` in oclif `cacheDir`.

### 1.5 oclif config (`cli/package.json:103-129`)
- `bin: internxt`, `commands: ./dist/commands`, `topicSeparator: " "`, `topics: {}`.
- plugins: `@oclif/plugin-autocomplete`, `@oclif/plugin-warn-if-update-available`.
- `hooks.prerun`: `[./dist/hooks/prerun/version_check, ./dist/hooks/prerun/auth_check]` — run **sequentially in that order** for the root plugin (`@oclif/core/lib/config/config.js:455-470`: `for (const hook of hooks) await …`).
- warn-if-update-available: `timeoutInDays: 1`, `frequency: 6`, `frequencyUnit: hours`, `registry: https://registry.npmjs.org`, custom message (docker vs npm variant). The plugin spawns a detached child that GETs `https://registry.npmjs.org/@internxt/cli` (5 s timeout) and writes dist-tags to `<cacheDir>/version` (`plugin-warn-if-update-available/lib/get-version.js`); warns when `latest` > current. This is separate from, and in addition to, the API compatibility check (§5.2).

### 1.6 Common flags on every command in this document (`cli/src/utils/cli.utils.ts:87-103`)
- `-x, --non-interactive` (env `INXT_NONINTERACTIVE`, helpGroup `helper`): never prompt; throw instead.
- `--debug` (env `INXT_DEBUG`, helpGroup `helper`): on error (non-json) also writes the error to the winston logger via `ErrorUtils.report`.
- `--json`: oclif `enableJsonFlag = true` on every command.

### 1.7 Output conventions
- `CLIUtils.success` → `✓ ${message}` green; `CLIUtils.error` → `⚠ Error: ${message}` red; `CLIUtils.warning` → `⚠ Warning: ${message}` colour `#a67805`; `CLIUtils.log` plain (`cli.utils.ts:27-41`). All go through `this.log` (stdout), which oclif **suppresses entirely when `--json`** (`@oclif/core/lib/command.js:250-256`).
- `CLIUtils.consoleLog` = raw `console.log` — NOT suppressed in json mode (`cli.utils.ts:43-46`).
- Success with `--json`: oclif prints the object returned by `run()` via `logJson` = pretty-printed (2-space) JSON on stdout (`command.js:192-193,257-259`), only if the result is truthy.
- Errors: every command overrides `catch` → `CLIUtils.catchError(...)` then `this.exit(1)` ⇒ **exit code 1**.
  `catchError` (`cli.utils.ts:265-308`):
  - message = `error.message` + (if the error has `data.message` from the API: `" [" + apiMessage + "]"`; array messages joined with `", "`); if empty → `JSON.stringify(error)`. For version-unsupported errors the message is the `ClientVersionUnsupportedError` message instead.
  - json mode: `console.log(JSON.stringify({ success:false, message, command, requestId?, code? }))` — **single-line** JSON; `requestId` from `error.requestId | error.xRequestId | error.data.requestId` (`errors.utils.ts:45-55`); `code: "CLIENT_VERSION_UNSUPPORTED"` only for that case.
  - non-json: `⚠ Error: <message>[ (requestId: <id>)]`; spinner stopped with red `failed ✕`.
- Commands that *return* `{ success:false, … }` without throwing (whoami/logout/config "not logged in") exit **0**.
- Spinner (`ux.action`, stderr): `CLIUtils.doing(msg)` / `done` → green `done ✓` / `failed`; no-ops in json mode.

---

## 2. Commands

### 2.1 `internxt login` (SSO / universal link) — `cli/src/commands/login.ts`
Flags: common + `-p, --port <int>` (alias `port`, env `INXT_LOGIN_SERVER_PORT`; "If not specified, a random available port will be used"). No args, no aliases.
Prerun: version check applies; auth check skipped.

Flow (`login.ts:29-52`, `universal-link.service.ts`):
1. `UniversalLinkService.loginSSO(jsonFlag, log, port)` (`:50-108`):
   - `http.createServer(handler)`; `server.listen(forcedPort /*default 0*/, cb)` — **no host given → binds all interfaces** (Node default `::`/`0.0.0.0`), random port when 0 (`:87`).
   - On listening: `redirectUri = base64("http://127.0.0.1:${port}/callback")` (`:90`); login URL = `${DRIVE_WEB_URL}/login?universalLink=true&redirectUri=<urlencoded base64>` built with `URLSearchParams` (param order `universalLink`, `redirectUri`; `:41-48`).
   - Prints (via `this.log`, hidden in json): `Opening browser for login...`, `If the browser doesn’t open automatically, visit:` (note the typographic apostrophe).
   - Prints via raw `console.log` (always): the URL, or in json mode the literal string `{ "loginUrl": "<url>" }` (`:96-98`).
   - `await open(loginUrl)`; on failure warning `Could not open browser automatically.`; then log `Waiting for authentication...`.
   - No timeout: waits forever for a request.
2. Request handler (`:52-85`) — fires on **any** request path/method (the `/callback` path is never checked):
   - Parses query params `mnemonic`, `newToken`, `privateKey`. If any is missing/empty → `Error('Login has failed, please try again')`.
   - `getUserCredentials` (`:13-39`): each param is **base64 → utf-8 decoded**: `clearMnemonic`, `clearToken`, `clearPrivateKey`. Then `AuthService.refreshUserToken(clearToken, clearMnemonic, clearPrivateKey)` (§5.3) → `GET /users/cli/refresh` with `Bearer clearToken`.
   - Result: `user = { ...refreshResponse.user, mnemonic: clearMnemonic, keys: { ecc: { privateKey: clearPrivateKey, publicKey: <from refresh> }, kyber: { privateKey, publicKey: <both verbatim from refresh response> } } }`, **`token: clearToken`** (the token from the callback, NOT the `newToken` returned by the refresh call — `:37`).
   - Success → HTTP `302 Location: ${DRIVE_WEB_URL}/auth-link-ok`. Failure → `302 Location: ${DRIVE_WEB_URL}/auth-link-error` (+ `?reason=CLIENT_VERSION_UNSUPPORTED` if that was the cause) and the promise rejects.
   - `finally`: `server.closeAllConnections(); server.close()` — the server handles exactly ONE request; a stray request (e.g. favicon) without the params fails the login.
3. `SdkManager.init({ token })`; `CacheService.clearCaches()`; `ConfigService.saveUser(loginCredentials)` (§4).
4. Output: `✓ Succesfully logged in to: <email>` (sic "Succesfully"). JSON: `{ "success": true, "message": "Succesfully logged in to: <email>", "login": { "user": {...}, "token": "..." } }` — includes clear mnemonic, private keys and token.

UNVERIFIED (drive-web side, not in these repos): the exact inner encoding of the `privateKey` query param. The CLI stores `utf8(base64decode(param))` as `keys.ecc.privateKey`; for consistency with legacy login (which stores base64(armored PGP key)) the web would have to send base64(base64(armored)).

### 2.2 `internxt login-legacy` — `cli/src/commands/login-legacy.ts`
Flags (all optional strings) + common:
| Flag | Char | Aliases | Env | Notes |
|---|---|---|---|---|
| `--email` | `-e` | `mail` | `INXT_USER` | |
| `--password` | `-p` | `pass` | `INXT_PASSWORD` | plain password |
| `--twofactor` | `-w` | `two`, `two-factor` | `INXT_TWOFACTORCODE` | 6-digit TOTP, helpValue `123456` |
| `--twofactortoken` | `-t` | `otp`, `otp-token` | `INXT_OTPTOKEN` | TOTP secret; has priority over `--twofactor` |

Prerun: version check applies; auth check skipped.

Value acquisition `CLIUtils.getValueFromFlag` (`cli.utils.ts:105-143,178-212`):
- flag value present & valid → use. Present & invalid → non-interactive: throw validation error; interactive: print `⚠ Error: <validation msg>` and fall to prompt.
- no value & non-interactive → `NoFlagProvidedError`: `No <flagname> flag has been provided` (flag names `email`, `password`, `twofactor`).
- prompt up to 3 attempts (`maxAttempts ?? 3`); on each invalid answer (while attempts remain) warning `<validation msg>, please type it again`; after the 3rd throw the validation error.

| Value | Prompt text | Prompt type (`inquirer.utils.ts`) | Validation | Error message |
|---|---|---|---|---|
| email | `What is your email?` | `input` | `auth.isValidEmail` (lowercases then RFC-5322 regex, `lib/src/auth/isValidEmail.ts`) | `Email is not valid` |
| password | `What is your password?` | `password` with `mask:false` (no echo at all) | `str.trim().length > 0` | `Password can not be empty` |
| 2FA code | `What is your two-factor code?` | `password` with `mask:true` (echo `*`) | `/^\d{6}$/` | `Two factor auth code is not valid (it must be 6 digit long)` |

Flow (`login-legacy.ts:55-92`):
1. email, password as above.
2. `AuthService.is2FANeeded(email)` → `POST /auth/login {email}` (email **as typed, not lowercased**) → `tfa === true`. On failure: rethrow if version-unsupported, else `new Error(error.message ?? 'Login error')` (drops API body message) (`auth.service.ts:66-73`).
3. If 2FA enabled: if `--twofactortoken` non-blank → `new OTPAuth.TOTP({ secret: token, digits: 6 }).generate()` (otpauth defaults: SHA1, 30 s period, secret string parsed as base32); else get code from `--twofactor`/prompt. If 2FA is not enabled the flags are ignored and `tfa` is `undefined` (omitted from JSON).
4. `AuthService.doLogin(email, password, twoFactorCode)` (§3).
5. `SdkManager.init({ token: newToken })`; `CacheService.clearCaches()`; `ConfigService.saveUser`.
6. Output identical to `login`: `✓ Succesfully logged in to: <email>`; JSON `{ success:true, message, login:{ user, token } }`.

### 2.3 `internxt logout` — `cli/src/commands/logout.ts`
Flags: common only. Both prerun hooks skipped (works even when client version is blocked).
1. `ConfigService.readUser()`.
2. If a user exists: `AuthService.logout()` (`auth.service.ts:221-234`): clears in-memory caches; re-reads user; if `user.token` → `GET /auth/logout` with `Authorization: Bearer <token>`. **All errors swallowed** (`catch { }`), but the request is awaited. Then `ConfigService.clearUser()` (truncates the credentials file to empty, §4). Output `✓ User logged out successfully.`; JSON `{ success:true, message:"User logged out successfully." }`.
3. Else: `⚠ Error: No user is currently logged in.`; JSON `{ success:false, message:"No user is currently logged in." }`; exit 0.
Note: `logout.run` never calls `this.parse()`; flags are only parsed in `catch`. The local sqlite DB / webdav config are not touched.

### 2.4 `internxt whoami` — `cli/src/commands/whoami.ts`
Flags: common only. Auth check skipped; version check applies.
1. `readUser()`; none → `⚠ Error: You are not logged in.` / `{ success:false, message:"You are not logged in." }` (exit 0).
2. `checkUserAndTokens` (`:66-77`): invalid if `token` or `user.mnemonic` missing; `tokenStatus = validateTokenAndCheckExpiration(token)`; `valid = (VALID || REFRESH_REQUIRED) && bip39.validateMnemonic(mnemonic)`.
3. Not valid (INVALID, EXPIRED, or bad mnemonic) → `clearUser()`, `⚠ Error: Your session has expired. You have been logged out. Please log in again.` / `{ success:false, message }` (exit 0).
4. If `REFRESH_REQUIRED`: `refreshUserToken(token, mnemonic, keys.ecc.privateKey)` then `saveUser(refreshed)`. Any error is **silently ignored** except client-version-unsupported, which is rethrown (→ exit 1).
5. Output `✓ You are logged in as: <email>.`; JSON `{ success:true, message:"You are logged in as: <email>.", login: <credentials> }` — `login` is the **pre-refresh** object read from disk (full `{user, token}` including mnemonic/keys). `docker/entrypoint.sh:14-19` relies on `.login.user.email` of this JSON.

### 2.5 `internxt config` — `cli/src/commands/config.ts`
Flags: common + `-e, --extended` (boolean). **Auth check hook applies** (not in skip list) → runs `getAuthDetails()` first (may refresh token; "Missing credentials, please login first" + exit 1 if not logged in), so the in-command `You are not logged in.` branch (`:53-57`) is effectively only reachable if credentials vanish between hook and run.
1. `readUser()`.
2. In parallel, each with a 15 000 ms timeout (`MAX_USAGE_TIMEOUT`, `AsyncUtils.withTimeout`) and any failure → `'-'`:
   - `UsageService.fetchUsage()` → `GET /users/usage` → `.total` → `FormatUtils.humanFileSize` (1024 base, units B…YB, `Number(x.toFixed(2)) + ' ' + unit`).
   - `UsageService.fetchSpaceLimit()` → `GET /users/limit` → `.maxSpaceBytes` → `FormatUtils.formatLimit`: `'...'` if `<= 0`; `'infinity'` if `=== 99 * 1024^4` (`UsageService.INFINITE_LIMIT`); else humanFileSize.
3. Table (tty-table, headers `Key`/`Value`) rows in order: `Email`, `User name` (`${name} ${lastname}`), `Root folder ID` (`user.rootFolderId`), `Used space`, `Available space`; with `--extended` also `User ID` (`user.uuid`), `Created at` (`user.createdAt`).
4. JSON: `{ success:true, config: { "Email":…, "User name":…, "Root folder ID":…, "Used space":…, "Available space":…[, "User ID":…, "Created at":…] } }` (keys are the display labels; values are the formatted strings).

### 2.6 `internxt logs` — `cli/src/commands/logs.ts`
Flags: common only. Both hooks skipped. No network, no file IO.
Output: `Internxt CLI logs are located at <~/.internxt-cli/logs>`; JSON `{ success:true, message, path:"<dir>" }`.
Log files (winston, `logger.utils.ts`): `internxt-cli-error.log`, `internxt-cli-combined.log`, `internxt-webdav-error.log`, `internxt-webdav-combined.log`; JSON lines with timestamp, `service`, `version`, `os`, `node`; max 40 MiB × 5 files, tailable.

### 2.7 `internxt add-cert` — `cli/src/commands/add-cert.ts`
Flags: common only. Alias `add:cert`. **Both hooks apply** (not in any skip list) ⇒ requires a logged-in valid session even though it does no API call.
Runs (child_process `exec`): win32 → `powershell -ExecutionPolicy Bypass -File "<pkg>/scripts/add-cert.ps1" -certPath "<~/.internxt-cli/certs/cert.crt>"`; darwin/linux → `bash "<pkg>/scripts/add-cert.sh" "<cert>"`; other → `Error('Unsupported OS: <platform>')`. Script stdout is logged; on failure stderr logged and error thrown. Success: `✓ Certificate successfully added to the trusted store.`; JSON `{ success:true, message }`. (Script contents belong to 04-webdav-docker.md.)

---

## 3. Legacy login — exact protocol and crypto

All calls use base URL `DRIVE_NEW_API_URL` and **basic headers only (no Authorization)**.

### Step A — security details (called TWICE per login)
`POST /auth/login` body `{ "email": <email> }` → `{ sKey: string, tfa: boolean|null }` mapped to `{ encryptedSalt: sKey, tfaEnabled: tfa === true }` (`sdk/src/auth/index.ts:366-381`).
- 1st call: from `is2FANeeded(email)` with the email as entered (`login-legacy.ts:62`).
- 2nd call: inside `authClient.loginAccess` with `email.toLowerCase()` (`auth.service.ts:30`, `sdk/src/auth/index.ts:280`).

### Step B — password hash (`CryptoService.cryptoProvider.encryptPasswordHash`, `crypto.service.ts:13-17`)
1. `salt = decryptText(encryptedSalt)` — `sKey` is a **hex** string in CryptoJS/OpenSSL salted format (§3.1) encrypted with `APP_CRYPTO_SECRET`; plaintext is the user's salt as a **hex string** (utf8).
2. `hash = PBKDF2-HMAC-SHA1(password = utf8(password), salt = hexdecode(salt), iterations = 10000, dkLen = 32 bytes)` → lowercase **hex** (64 chars) (`passToHash`, `crypto.service.ts:40-48`).
3. `encryptedPasswordHash = encryptText(hashHex)` — AES (§3.1) of the hex string with `APP_CRYPTO_SECRET`, fresh random 8-byte salt each time → hex output (non-deterministic).

### 3.1 "CryptoJS-compatible" text cipher (`crypto.service.ts:78-114,174-188`)
Used for: `sKey` decryption, password-hash wrapping, mnemonic decryption, and the credentials file.
- Encoding: **hex** of `"Salted__"` (8 ASCII bytes) ‖ `salt` (8 random bytes) ‖ ciphertext.
- Cipher: **AES-256-CBC**, PKCS#7 padding (Node default), plaintext utf8.
- KDF (OpenSSL `EVP_BytesToKey`, MD5, 1 iteration; "TRANSFORM_ROUNDS = 3" = three chained digests): `P = utf8(secret) ‖ salt`; `D1 = MD5(P)`, `D2 = MD5(D1 ‖ P)`, `D3 = MD5(D2 ‖ P)`; `key = D1 ‖ D2` (32 bytes), `iv = D3` (16 bytes).
- Decrypt: hex-decode, salt = bytes `[8,16)`, ciphertext = bytes `[16,…)`; the first 8 bytes are **not verified** to be `Salted__`.
- `encryptText/decryptText` use secret `APP_CRYPTO_SECRET` (from the packaged `.env`); `*WithKey` variants take any secret.

### Step C — key generation, on EVERY login (`cryptoProvider.generateKeys`, `crypto.service.ts:18-32`; `keys.service.ts:37-49`)
- `openpgp.generateKey({ userIDs: [{ email: 'inxt@inxt.com' }], curve: 'ed25519Legacy' })` (armored output, default).
- `keys.ecc.publicKey = base64(utf8 armored public key)`.
- `keys.ecc.privateKeyEncrypted = aes.encrypt(armoredPrivateKey, password, { iv: APP_MAGIC_IV, salt: APP_MAGIC_SALT })` — `@internxt/lib` AES-GCM (§3.2) with the **fixed** IV and salt from env.
- `keys.kyber = { publicKey: null, privateKeyEncrypted: null }` — the CLI never generates Kyber keys.
- The revocation certificate is generated but not sent.
(Server semantics — presumably only stored when the account has no keys — are UNVERIFIED; the response keys are what the CLI then uses.)

### 3.2 `@internxt/lib` `aes` (`lib/src/aes/encrypt.ts`, `decrypt.ts`)
- Output: **base64** of `salt(64) ‖ iv(16) ‖ authTag(16) ‖ ciphertext`.
- Key: `PBKDF2-HMAC-SHA512(password utf8, salt, 2145 iterations, 32 bytes)`.
- Cipher: **AES-256-GCM** with a **16-byte IV**, no AAD, utf8 plaintext.
- Encrypt with `aesInit` → iv/salt are hex-decoded from it (else random). Decrypt throws `Length 0, cannot decrypt` if any of the four parts is empty.

### Step D — access call
`POST /auth/cli/login/access` (`sdk/src/auth/index.ts:276-304`) body:
```json
{
  "email": "<lowercased email>",
  "password": "<encryptedPasswordHash hex>",
  "tfa": "<6 digits>",            // omitted when undefined
  "keys": {
    "ecc":   { "publicKey": "<base64 armored pub>", "privateKey": "<aes-gcm base64>" },
    "kyber": { "publicKey": null, "privateKey": null }
  }
}
```
Response (schema `LoginAccessResponseDto`, `sdk/src/schema.ts:5500-5505`): `{ user: UserDto, token, userTeam, newToken }`. Documented 402 = "current tier does not allow CLI/Rclone access". The CLI uses only `user` and `newToken` (`auth.service.ts:35-36`); legacy `token` and `userTeam` are discarded.

### Step E — decrypting what came back (`auth.service.ts:38-56`)
- `mnemonic = decryptTextWithKey(user.mnemonic, password)` — §3.1 cipher, hex input, **secret = the plain password**.
- `user.keys.ecc.privateKey = base64( aes.decrypt(user.keys.ecc.privateKey, password) )` — §3.2 decrypt (salt/iv read from the blob, 2145 iterations) gives the armored PGP private key text; it is then stored **base64-encoded**.
- If `user.keys?.kyber?.privateKey` truthy: same → `base64( aes.decrypt(kyberPrivEnc, password) )`.
- `CryptoService.decryptPrivateKey` (`crypto.service.ts:190-201`): if the encrypted key is falsy or `length <= 129` (`MINIMAL_ENCRYPTED_KEY_LEN`) returns `''` (→ stored `''`); any decrypt failure → `Error('Private key is corrupted')`.
- Wrong password surfaces either as the API error on step D, or as a Node cipher error when decrypting the mnemonic.
- Returned `LoginCredentials = { user: { ...user (ALL server fields), mnemonic: clearMnemonic }, token: newToken }`.

### Kyber / hybrid decryption (present but unused)
`KeysService.hybridDecryptMessageWithPrivateKey` (`keys.service.ts:58-101`) has **no callers** in 1.6.13 (workspaces were removed). For reference: message `"SHlicmlkTW9kZQ==$<kyberCtB64>$<eccCtB64>"` (prefix = base64 `HybridMode`); Kyber-512 decapsulate (`@dashlane/pqc-kem-kyber512-node`), ECC part = `atob()` → armored OpenPGP message decrypted with the base64-armored private key (checks message key ID == first subkey ID, else `The key does not correspond to the ciphertext`); result hex XORed with `blake3(kyberSecret, bits = len*4)` (`crypto.utils.ts:15-35`) and decoded utf8.

---

## 4. Credentials file

- Path: `~/.internxt-cli/.inxtcli` (`constants/configs.ts:6`).
- Content: a single **hex string** = §3.1 cipher (`AES-256-CBC`, EVP_BytesToKey-MD5, `Salted__`+8-byte random salt) keyed by `APP_CRYPTO_SECRET` (a constant shipped in the package ⇒ obfuscation, not secrecy) over `JSON.stringify(loginCredentials)` (`config.service.ts:43-51`).
- Write: ensure dir exists (`fs.access` else non-recursive `fs.mkdir`, default mode), write `.inxtcli.tmp` (utf8, default mode — no chmod), then `fs.rename` over the real file (atomic replace).
- Clear (`clearUser`, `:57-68`): if the file exists and size > 0 → **overwrite with empty string** (file is kept, not deleted); ENOENT ignored; other errors thrown.
- Read (`readUser`, `:75-87`): in-memory cache first (`CacheService` key `auth:details`, TTL 15 min, `cache.service.ts`); else read+decrypt+`JSON.parse`; **any** failure (missing, empty, corrupt) → `undefined`. NB: a file read does not populate the cache; only `saveUser` does.
- Single account only; no multi-account, no workspace data.

Plaintext shape `LoginCredentials` (`types/command.types.ts:1-30`):
```jsonc
{
  "user": {
    // typed fields the CLI relies on:
    "userId": "...",        // network/bridge password source (bridge pass = userId)
    "uuid": "...", "email": "...", "name": "...", "lastname": "...", "username": "...",
    "bridgeUser": "...",    // network user
    "bucket": "...", "rootFolderId": "<uuid>",
    "mnemonic": "<CLEAR bip39 mnemonic>",
    "keys": {
      "ecc":   { "publicKey": "...", "privateKey": "<base64(armored PGP private key)>" },
      "kyber": { "publicKey": "...", "privateKey": "..." }
    },
    "createdAt": "...", "avatar": null, "emailVerified": true
    // PLUS every other field the server returned (spread `...user`): e.g. root_folder_id, credit,
    // registerCompleted, backupsBucket, sharedWorkspace, hasReferralsProgram, teams,
    // lastPasswordChangedAt, privateKey, publicKey, revocateKey, … (schema UserResponseDto, sdk/src/schema.ts:3728-3754)
  },
  "token": "<JWT (newToken)>"
}
```
Only one token is stored (the "new" JWT); there is no separate refresh token.
After a token refresh (§5.3) `user` is replaced by the `/users/cli/refresh` user object with `mnemonic` and `keys.ecc.privateKey` carried over locally, and `keys.kyber.privateKey` taken **verbatim from the refresh response** (i.e. whatever form the server returns, not locally decrypted).

Other file in this document — `~/.internxt-cli/client-compatibility.json` (plain JSON, `client-compatibility.service.ts:25-31`): `{ clientVersion, apiUrl, checkedAt (ms epoch), compatibility?: { status, message?, recommendedVersion?, sunsetAt? }, recommendedWarnedAt? }`. A file with no `compatibility` key means the fetch failed or the body had no recognised `status`.

---

## 5. Session / token lifecycle

### 5.1 Token status (`lib/src/auth/*`, used via `ValidationService.validateTokenAndCheckExpiration`)
- `validateJwt(token)`: must be a string with exactly 3 dot-separated segments; header (base64url→JSON) must have string `alg`; payload must have numeric `exp >= 0`; `iat` numeric or null. **No signature check.** Failure ⇒ `INVALID`.
- `now = floor(Date.now()/1000)`; `EXPIRED` if `exp - now <= 0`.
- `REFRESH_REQUIRED` if `0 < exp - now <= threshold`, `threshold = (exp - iat) / 2` when `iat` is a number, else `6 h` (21600 s). I.e. refresh once **half the token lifetime** has elapsed.
- else `VALID`.

### 5.2 Prerun hook 1 — client compatibility (`hooks/prerun/version_check.ts`, `services/client-compatibility.service.ts`)
Skipped for (`isAllowedWhenUnsupported`, `version_check.ts:13-18`): `logout`, `logs`, `webdav-config`, plugin commands `help`/`autocomplete` (id equal or `help:*`/`autocomplete:*`), commands without id, and `webdav` when any argv token (lowercased) is `disable`, `stop` or `status`. Everything else (incl. `login`, `login-legacy`, `whoami`, `config`, `add-cert`) is checked.

`evaluate()`:
1. `INXT_SKIP_VERSION_CHECK` truthy → `{}`.
2. Read cache; it is discarded if `clientVersion !== package version` or `apiUrl !== DRIVE_NEW_API_URL`; cached `compatibility` is re-validated.
3. `expired = cached status !== 'unsupported' && now - checkedAt >= 6 h` (`COMPATIBILITY_CACHE_TTL_MS`). **An `unsupported` verdict is never re-fetched** for the same version+apiUrl (only upgrading, changing API URL, or deleting the file clears it).
4. If no cache or expired: `GET ${DRIVE_NEW_API_URL}/clients/compatibility` via plain axios (not the SDK client), headers = `basicHeaders` (§6), **timeout 2000 ms**, no auth, no body. Any error/timeout/unrecognised body → `undefined` → previous cached compatibility is kept. `checkedAt` is set to now either way (so failures are also cached for 6 h). No request at all if `DRIVE_NEW_API_URL` is unset.
   Response used: `status` ∈ `up_to_date | update_recommended | deprecated | unsupported` (anything else ⇒ ignore whole body), optional strings `message`, `recommendedVersion`, `sunsetAt`.
5. Verdict:
   - `unsupported` → block: `ClientVersionUnsupportedError` message = `<api message | "This version of the Internxt CLI is no longer supported.">` + ` Installed version: 1.6.13[, recommended version: X].` + ` Update with: npm install -g @internxt/cli@latest` (docker: `Pull the latest image with: docker pull internxt/webdav:latest`). Hook calls `catchError` (json: `{success:false,message,command,code:"CLIENT_VERSION_UNSUPPORTED"}`) and `this.exit(1)`.
   - `deprecated` → warning on **stderr** every run: `⚠ Warning: <message | "This version of the Internxt CLI is deprecated."> Installed version: …. [It will stop working on D MMMM, YYYY. | It was scheduled to stop working on D MMMM, YYYY.] <update instructions>` (date in UTC).
   - `update_recommended` → same style warning (`"A newer version of the Internxt CLI is available."` fallback, no sunset notice) at most once per hour (`recommendedWarnedAt`, `UPDATE_RECOMMENDED_WARNING_INTERVAL_MS`).
   - Warnings are printed even with `--json` (they go to stderr via `ux.stderr`).
6. Cache written (best effort) when changed.

Additionally the API itself can reject any request with a body `{ errorCode: "CLIENT_VERSION_UNSUPPORTED", message?, recommendedVersion? }`; `ErrorUtils.isClientVersionUnsupported` (`errors.utils.ts:91-94`) detects this on `error.data.errorCode` and it is surfaced the same way (and never clears credentials).

### 5.3 Prerun hook 2 — auth check (`hooks/prerun/auth_check.ts`)
Skipped for (`CommandsToSkip`, matched by class name or id, lowercased): `whoami`, `login`, `login-legacy`, `logout`, `logs`, `webdav`, `webdav-config`, `autocomplete`. Runs for everything else (all drive commands, `config`, `add-cert`). (`help` is not in the list — UNVERIFIED whether oclif's built-in help goes through `prerun` here.)

Steps: spinner `Checking credentials` → `AuthService.getAuthDetails()` → `SdkManager.init({ token })` → spinner done and its line erased (`\x1b[1A` + clearLine) → `DatabaseService.instance.initialize()` (sqlite; see 04-webdav-docker.md §6). On error: `catchError` + `opts.context.exit(1)`.

`AuthService.getAuthDetails()` (`auth.service.ts:83-123`):
1. `readUser()`; missing `token` or `user.mnemonic` → `MissingCredentialsError` `Missing credentials, please login first`.
2. token `INVALID` or mnemonic fails `bip39.validateMnemonic` → `InvalidCredentialsError` `Corrupted credentials, please login again`. (Credentials are NOT cleared here.)
3. token `EXPIRED` → `ExpiredCredentialsError` `The session has expired, please login again`. (NOT cleared here; `whoami` is what clears.)
4. `REFRESH_REQUIRED` → `refreshUserToken(token, mnemonic, keys.ecc.privateKey)`. On error: `clearUser()` **only if** `shouldClearUserAfterRefreshError` (`:125-141`): error is Invalid/ExpiredCredentialsError, or (not version-unsupported and) HTTP status (from `error.response.status | error.status | error.statusCode`) is 4xx **except 408 and 429**. Caveat for network failures: the SDK's `AxiosUnknownError` carries a synthetic `status` — 500 when a request was sent but no response arrived (→ credentials kept), 400 when the request was never sent (→ credentials cleared). The error is always rethrown (command fails, exit 1).
5. `SdkManager.init({ token })`; if refreshed → `saveUser(newCreds)`.

`AuthService.refreshUserToken(oldToken, mnemonic, privateKey)` (`:168-204`):
- `SdkManager.init({ token: oldToken })`; invalid mnemonic → `InvalidCredentialsError`.
- `GET /users/cli/refresh` with `Authorization: Bearer <oldToken>` (`sdk/src/drive/users/index.ts:85-89`). Response `RefreshUserTokensDto`: `{ oldToken?, newToken, user: UserResponseDto }`; documented 402 = tier does not allow CLI access.
- `SdkManager.init({ token: newToken })`.
- Returns `{ user: { ...newCreds.user, mnemonic (local), keys: { ecc: { privateKey: local, publicKey: server }, kyber: { privateKey: server, publicKey: server } } }, token: newToken }`. Throws TypeError if the response has no `user.keys.ecc`/`kyber` objects.

Where refresh happens: prerun auth hook (any non-skipped command), `whoami` (best effort), SSO login (always, to fetch the user object — but the old token is kept, §2.1), and, in other commands, `download-file`, webdav start/handlers/middleware via `getAuthDetails`. There is **no background timer** and **no 401-triggered refresh**: `unauthorizedCallback` is never supplied, so the SDK's 401 callback is a no-op (`sdk/src/shared/http/client.ts:55-57,335-337`).

### 5.4 SdkManager (`services/sdk-manager.service.ts`)
- Static `apiSecurity = { token, retryOptions: { maxRetries: 3 } }` set by `SdkManager.init`. `getAuth()`/`getUsers()` tolerate missing security (login path); `getStorage()` etc. throw `Api security properties not found in SdkManager`.
- App details: `clientName = package.json.clientName = "internxt-cli"`, `clientVersion = package.json.version = "1.6.13"`, `desktopHeader = DESKTOP_HEADER`.
- A fresh SDK client (new axios instance) is created per call.

---

## 6. HTTP layer (SDK) — headers, errors, retry

Headers (`sdk/src/shared/headers/index.ts`):
- Basic (unauthenticated: `/auth/login`, `/auth/cli/login/access`, `/clients/compatibility`):
  - `content-type: application/json; charset=utf-8`
  - `internxt-version: 1.6.13`
  - `internxt-client: internxt-cli`
  - `x-internxt-desktop-header: <DESKTOP_HEADER>`
- Authenticated (`headersWithToken`): the above + `Authorization: Bearer <token>`. `x-internxt-workspace` is never sent (no workspaceToken). No custom headers. User-Agent is axios' default (`axios/1.21.1`; not set by the CLI).
- `content-type` is sent even on GETs.

Client (`sdk/src/shared/http/client.ts`): axios instance with `baseURL`, `withCredentials:false`; response interceptor returns `response.data`; errors normalised to
- `AxiosResponseError { message (axios message e.g. "Request failed with status code 401"), request: "<method> <baseURL><url>", data: <response body>, status, xRequestId: response.headers['x-request-id'] }` when a response exists (401 additionally calls the no-op unauthorized callback);
- `AxiosUnknownError { message, request, status: error.request ? 500 : 400, code }` otherwise.
The CLI's printed error is therefore `"<axios message> [<body.message>]"` (+ ` (requestId: <x-request-id>)`).

Retry (`sdk/src/shared/http/retryWithBackoff.ts`): only on `error.status === 429`, waits `retry-after` seconds (cap 70 s), up to `maxRetries` (3 from SdkManager; none at all before `SdkManager.init`, i.e. during legacy login's own calls). **Effectively dead code for API responses**: it reads `error.headers['retry-after']`, but `AxiosResponseError` has no `headers` property (only `AppError` does), so a 429 is rethrown immediately.

---

## 7. Endpoint table (this document)

Base URL for all rows: env `DRIVE_NEW_API_URL` (default `https://gateway.internxt.com/drive`).

| # | METHOD path | Auth | Request body | Response fields used | Why | Command(s) / caller |
|---|---|---|---|---|---|---|
| 1 | `GET /clients/compatibility` | none (basic headers); plain axios, 2 s timeout | — | `status`, `message`, `recommendedVersion`, `sunsetAt` | block/warn outdated client; cached 6 h | prerun `version_check` for all commands except logout, logs, webdav-config, help, autocomplete, `webdav disable|stop|status` |
| 2 | `POST /auth/login` | none (basic headers) | `{ email }` | `sKey` (encrypted salt, hex), `tfa` | (a) is 2FA needed; (b) salt for password hash | `login-legacy` (twice: `is2FANeeded` with raw email, then inside `loginAccess` with lowercased email) |
| 3 | `POST /auth/cli/login/access` | none (basic headers) | `{ email, password: <AES-hex(PBKDF2 hash hex)>, tfa?, keys: { ecc: { publicKey, privateKey }, kyber: { publicKey: null, privateKey: null } } }` | `user` (entire object; esp. `mnemonic`, `keys.ecc.privateKey`, `keys.kyber.privateKey`, `email`, `uuid`, `userId`, `bridgeUser`, `bucket`, `rootFolderId`, `name`, `lastname`, `createdAt`), `newToken` | authenticate, obtain JWT + encrypted mnemonic/keys | `login-legacy` |
| 4 | `GET /users/cli/refresh` | `Authorization: Bearer <current token>` | — | `newToken`, `user` (entire; `user.keys.ecc.publicKey`, `user.keys.kyber.{publicKey,privateKey}` read explicitly) | renew JWT / fetch user profile after SSO | `login` (always; newToken discarded), `whoami` (if REFRESH_REQUIRED), prerun `auth_check` → `getAuthDetails` (if REFRESH_REQUIRED) for all non-skipped commands, webdav paths |
| 5 | `GET /auth/logout` | `Authorization: Bearer <token>` | — | none (errors ignored) | server-side session invalidation | `logout` |
| 6 | `GET /users/usage` | Bearer | — | `total` (also returns `drive`, `backups`) | used space | `config` (cached 15 min in-process) |
| 7 | `GET /users/limit` | Bearer | — | `maxSpaceBytes` | space limit | `config` (cached 15 min in-process) |

Non-API network in this document:
- Browser → `${DRIVE_WEB_URL}/login?universalLink=true&redirectUri=<b64 "http://127.0.0.1:PORT/callback">`; web → `GET http://127.0.0.1:PORT/callback?mnemonic=<b64>&newToken=<b64>&privateKey=<b64>`; CLI answers `302` to `${DRIVE_WEB_URL}/auth-link-ok` or `/auth-link-error[?reason=CLIENT_VERSION_UNSUPPORTED]`.
- `GET https://registry.npmjs.org/@internxt/cli` (oclif update-notifier plugin, detached child).

---

## 8. Notable behaviours

1. **SSO keeps the callback token**, not the `newToken` from the mandatory `/users/cli/refresh` call (`universal-link.service.ts:37`); the refresh is only used to fetch the user object (and as a tier/402 check).
2. **SSO cannot obtain a decrypted Kyber private key**: `keys.kyber.privateKey` is whatever `/users/cli/refresh` returns. Same after any token refresh — a legacy-login-decrypted Kyber key is **overwritten by the server value on the first refresh**. (Harmless in upstream because nothing uses Kyber in 1.6.13.)
3. Legacy login **double-base64s the Kyber key**: `base64(aes.decrypt(...))` where the decrypted value is presumably already base64 (UNVERIFIED server format); ECC key is stored as `base64(armored PGP text)`.
4. Legacy login generates and uploads a **new ed25519 PGP key pair on every login** (encrypted with the user's password using the fixed `APP_MAGIC_IV`/`APP_MAGIC_SALT`), and sends `kyber: {publicKey:null, privateKey:null}`.
5. `/auth/login` is hit twice per legacy login; first with un-normalised email case.
6. `tfa` is only sent when the server says 2FA is enabled; `--twofactortoken` wins over `--twofactor`; `--twofactor` must match `^\d{6}$`.
7. Password-derived values: PBKDF2-**SHA1**/10000/32 bytes with hex-decoded salt, hex output, then wrapped with the static `APP_CRYPTO_SECRET` using MD5-EVP_BytesToKey AES-256-CBC, **hex** (not base64) `Salted__` format. Mnemonic uses the same cipher keyed by the raw password. Private keys use AES-256-GCM/PBKDF2-SHA512/2145 base64 (`salt64|iv16|tag16|ct`).
8. Credentials file is hex text encrypted with a public constant; logout/expiry **truncates** it to zero bytes instead of deleting; unreadable file == not logged in (never an error).
9. The JSON outputs of `login`, `login-legacy`, `whoami` contain the clear mnemonic, private keys and token under `login`.
10. In json mode `login` emits two stdout documents: first the literal line `{ "loginUrl": "…" }`, later the pretty-printed result. Error JSON is single-line and has a different shape (`{success:false,message,command[,requestId][,code]}`) than oclif's default.
11. Messages contain the typo `Succesfully logged in to: <email>`.
12. Not-logged-in results from `whoami`/`logout` exit 0 with `success:false`; thrown errors exit 1.
13. `whoami` on EXPIRED/INVALID token or invalid mnemonic **logs the user out** (truncates file); `getAuthDetails` (prerun hook) does not clear in those cases, but does clear when a refresh attempt fails with 4xx other than 408/429 (and not for version-unsupported).
14. `whoami` swallows refresh failures and returns pre-refresh credentials.
15. `config` and `add-cert` require a valid session (auth hook); `whoami`, `login*`, `logout`, `logs`, `webdav`, `webdav-config`, `autocomplete` do not. `logout`/`logs` also bypass the version block.
16. Token refresh threshold is 50 % of JWT lifetime (`(exp-iat)/2`), 6 h fallback without `iat`; JWT signature never verified client-side.
17. SSO callback server binds all interfaces, accepts any path, handles a single request, has no timeout, no `state`/CSRF parameter; secrets arrive as base64 query params over plain HTTP loopback.
18. An `unsupported` compatibility verdict is cached forever for that version+API URL; failed compatibility fetches are also cached for 6 h; the fetch has a 2 s timeout and fails open.
19. 429 retry (`maxRetries: 3`) is configured but never actually triggers for API responses (missing `headers` on `AxiosResponseError`). 401 never triggers refresh/logout.
20. Every request carries `internxt-client: internxt-cli`, `internxt-version: 1.6.13`, `x-internxt-desktop-header: <DESKTOP_HEADER>` and `content-type: application/json; charset=utf-8` (also on GET).
21. Published package has no `NODE_ENV` in `.env` ⇒ unless the user exports `NODE_ENV=production`, winston also prints log records to the console (`logger.utils.ts:61-75`), e.g. with `--debug` errors.
22. In-process caches (auth 15 min TTL, usage/limit) matter only for the long-running webdav process; `saveUser` updates the auth cache, `clearUser` sets it to `undefined`, login/logout call `clearCaches()`.

## 9. UNVERIFIED items (collected)
- Exact encoding drive-web uses for the SSO `privateKey` query param (web source not in these repos).
- Server-side handling of the `keys` sent on each legacy login, and the stored format of the Kyber private key.
- oclif scoped env var prefix (`INTERNXT_…`) for `CONTENT_TYPE` / `SKIP_NEW_VERSION_CHECK`.
- Whether oclif's built-in `help` passes through the `prerun` auth hook.
- Exact field list of `UserDto` returned by `/auth/cli/login/access` (CLI stores it wholesale).
