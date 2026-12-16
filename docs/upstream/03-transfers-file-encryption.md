# Official Internxt CLI — file content transfer and encryption (upload-file, upload-folder, download-file, thumbnails)

Derived from CODE only. All paths are relative to `upstream/`.

## 0. Versions and which code actually runs

| Component | Version | Where read | Notes |
|---|---|---|---|
| `@internxt/cli` | 1.6.13 | `cli/src/**` |  |
| `@internxt/sdk` (CLI's own) | **1.29.1** (pinned by the 1.6.13 release) | TS source `sdk/src/**`; compiled JS in `node_modules/@internxt/sdk/dist` | |
| `@internxt/inxt-js` | 3.3.6 | `inxt-js/src/**` | Performs ALL uploads (encryption + HTTP). |
| `@internxt/sdk` nested inside inxt-js | **1.16.2** | `node_modules/@internxt/inxt-js/node_modules/@internxt/sdk/dist` (`inxt-js/package.json:47`) | **Uploads use this copy**, not the CLI's 1.29.x. Start/finish-upload HTTP calls are issued by 1.16.2 code. |
| `@internxt/lib` | 1.5.2 | — | Not used for file content crypto. |
| `bip39` | 3.1.x | `node_modules/bip39/src/index.js` | mnemonic → seed. |

Split of responsibility:

- **Upload**: CLI → `NetworkFacade.uploadFile` (`cli/src/services/network/network-facade.service.ts:125-146`) → `Environment.upload` (`inxt-js/src/index.ts:135-162`) → `upload()` in `inxt-js/src/lib/core/upload/uploadV2.ts:151-188` → SDK 1.16.2 `uploadFile` / `uploadMultipartFile` (`.../inxt-js/node_modules/@internxt/sdk/dist/network/upload.js`). Cipher, hashing, PUTs are in inxt-js.
- **Download**: CLI → `NetworkFacade.downloadToStream` (`network-facade.service.ts:44-112`) → SDK 1.29.x `downloadFile` (`sdk/src/network/download.ts:21-74`) for link fetch + key derivation orchestration; the shard HTTP GET (`cli/src/services/network/download.service.ts`) and the decipher (`cli/src/services/crypto.service.ts:116-164`) are **reimplemented in the CLI**. inxt-js's own download code (`inxt-js/src/lib/core/download/**`) is NOT used.
- Key derivation for both directions: `GenerateFileKey` from `@internxt/inxt-js/build/lib/utils/crypto` (`network-facade.service.ts:5,27-29`; `uploadV2.ts:10,24-26`).

### inxt-js symbols actually used by the CLI (this document)

| Symbol | Used at | Purpose |
|---|---|---|
| `Environment` (constructor + `.upload`) | `cli/src/utils/cli.utils.ts:9,319-325`; `network-facade.service.ts:140` | whole upload pipeline |
| `GenerateFileKey` | `network-facade.service.ts:5,28` | download key derivation |
| (transitively via `Environment.upload`) `sha256`, `HashStream`, `ProgressNotifier`, `uploadParts`, `GenerateFileBucketKey`, `GetFileDeterministicKey` | inxt-js internals | |

Reimplemented in the CLI rather than taken from inxt-js: download HTTP fetch, AES-CTR decrypt stream incl. range support, stream joining, network basic-auth password hashing (`NetworkUtils.getAuthFromCredentials`, `cli/src/utils/network.utils.ts:12-17`; inxt-js does the same hashing itself for uploads at `uploadV2.ts:173`). Not used at all: `EncryptFilename`/`DecryptFileName`/`GenerateBucketKey` (AES-GCM name crypto), `Environment.download`, `getFileInfo`, `createFileToken`, `renameFile`.

---

## 1. Configuration, base URLs, auth

`ConfigService.get(key)` reads `process.env[key]` and throws `Config key <k> was not found in process.env` if empty (`cli/src/services/config.service.ts:32-36`). `bin/run.js:3` loads the packaged `.env` with dotenv (does not override already-set env vars, the dotenv default). The packaged `.env` (`cli/.env.template`) defines `DRIVE_WEB_URL` (`https://drive.internxt.com`), `DRIVE_NEW_API_URL` (`https://gateway.internxt.com/drive`), `NETWORK_URL` (`https://gateway.internxt.com/network`), and the constants `APP_CRYPTO_SECRET`, `APP_MAGIC_IV`, `APP_MAGIC_SALT` and `DESKTOP_HEADER`. The values of those four constants are not reproduced in these docs; read them from upstream's `.env.template`.

App details (`cli/src/services/sdk-manager.service.ts:58-64`): `clientName = "internxt-cli"` (`package.json` `clientName`), `clientVersion = "1.6.13"`, `desktopHeader = DESKTOP_HEADER`.

### 1.1 Drive API (base `DRIVE_NEW_API_URL`) — Bearer

`SdkManager.getStorage()` → `Drive.Storage.client(DRIVE_NEW_API_URL, appDetails, apiSecurity)` (`sdk-manager.service.ts:87-94`). `apiSecurity = { token, retryOptions: { maxRetries: 3 } }`, set in the prerun hook (`cli/src/hooks/prerun/auth_check.ts` → `SdkManager.init({ token })`, `sdk-manager.service.ts:24-32`).

Headers on every Drive call (`sdk/src/drive/storage/index.ts:756-775` → `sdk/src/shared/headers/index.ts:74-101` `headersWithToken`):

```
content-type: application/json; charset=utf-8
internxt-version: 1.6.13
internxt-client: internxt-cli
x-internxt-desktop-header: <DESKTOP_HEADER>      (only if non-empty)
Authorization: Bearer <token>
```
No `x-internxt-workspace` (CLI never sets `workspaceToken`).

Retry: `HttpClient.execute` wraps calls in `retryWithBackoff` (`sdk/src/shared/http/client.ts:86-92`, `retryWithBackoff.ts`): retries only when `error.status === 429` AND `error.headers['retry-after']` parses as an int; waits `min(retryAfter*1000, 70000)` ms; `maxRetries: 3` means at most 3 total attempts. **Quirk**: the error thrown by the HTTP client is `AxiosResponseError`, which has `status`, `data`, `xRequestId` but **no `headers` property** (`sdk/src/shared/types/errors.ts:21-35`), so `extractRetryAfter` returns `undefined` and the error is rethrown immediately — in practice the Drive client never retries. (Derived by reading; not executed. UNVERIFIED at runtime.)

Error normalisation: non-2xx → `AxiosResponseError(message, "<method> <baseUrl><url>", response)` with `.status`, `.data`; no response → `AxiosUnknownError` with `.status = 500|400` (`client.ts:328-343`).

### 1.2 Network ("bridge") API (base `NETWORK_URL`) — Basic

Credentials (`cli/src/utils/cli.utils.ts:339-354`): `user = loginUser.bridgeUser`, `pass = loginUser.userId`, `bucket = loginUser.bucket`, `mnemonic = loginUser.mnemonic` (plaintext mnemonic from stored credentials).

```
username = bridgeUser
password = lowercase_hex( SHA256( utf8_bytes(userId) ) )      // 64 hex chars
Authorization: Basic base64( username + ":" + password )
```
- Download client: `NetworkUtils.getAuthFromCredentials` (`cli/src/utils/network.utils.ts:12-17`) → `Network.client(NETWORK_URL, appDetails, { bridgeUser, userId: <sha256 hex> })` (`sdk-manager.service.ts:117-127`). The SDK option is confusingly named `userId` but it is the already-hashed password (`sdk/src/network/index.ts:63-70`).
- Upload client: `Environment` receives raw `bridgePass = userId` (`cli.utils.ts:319-325`) and hashes itself: `userId: sha256(Buffer.from(creds.pass)).toString('hex')` (`inxt-js/src/lib/core/upload/uploadV2.ts:162-175`). Same result.

Headers on Network calls (`headersWithBasicAuth`, `sdk/src/shared/headers/index.ts:128-157`):

```
content-type: application/json; charset=utf-8
internxt-version: 1.6.13
internxt-client: internxt-cli
x-internxt-desktop-header: <DESKTOP_HEADER>
Authorization: Basic <base64(bridgeUser:sha256hex(userId))>
lib: inxt-js                 (UPLOAD calls only — added by inxt-js, uploadV2.ts:164-169)
x-api-version: 2             (getDownloadLinks only — sdk/src/network/index.ts:210-213)
```
The Network `HttpClient` is created with no retry options (`sdk/src/network/index.ts:64`) and the CLI never calls `HttpClient.enableGlobalRetry` (grep of `cli/src`), so **no retries** on network API calls. No request timeouts are configured anywhere in this document (axios default = none; undici defaults apply to PUTs — UNVERIFIED exact undici defaults).

`prepareNetwork` (`cli.utils.ts:312-329`) builds both objects and returns `{ networkFacade, bucket, mnemonic }`. It performs **no HTTP**; the "Preparing Network" spinner is purely local.

---

## 2. Encryption — exact algorithms

### 2.1 Where it happens
- Encrypt: in-process, in inxt-js, `createCipheriv('aes-256-ctr', key, iv)` (`inxt-js/src/lib/core/upload/uploadV2.ts:72` single, `:123` multipart). Node stream pipeline `source → cipher → HashStream → ProgressNotifier → (PassThrough → HTTP PUT | part slicer)`.
- Decrypt: in-process, in the CLI, `createDecipheriv('aes-256-ctr', key, iv)` (`cli/src/services/crypto.service.ts:134,137`).
- Cipher: **AES-256-CTR**, no padding, no auth tag, ciphertext length == plaintext length. Algorithm descriptor `ALGORITHMS.AES256CTR = { type: 'AES256CTR', ivSize: 32 }` (`sdk/src/network/types.ts`; 1.16.2 `dist/network/types.js`). inxt-js throws `Invalid algorithm: <x>.` if type differs (`uploadV2.ts:68-70`).
- Counter semantics = Node/OpenSSL CTR: the 16-byte IV is the initial counter block, incremented as a 128-bit big-endian integer per 16-byte block.

### 2.2 Key derivation (`inxt-js/src/lib/utils/crypto/crypto.ts:97-114`)

```
seed       = BIP39 mnemonicToSeed(mnemonic, passphrase = "")
           = PBKDF2-HMAC-SHA512(password = UTF8(NFKD(mnemonic)),
                                salt     = UTF8("mnemonic"),
                                iterations = 2048, dkLen = 64)           // 64 bytes

bucketKey  = SHA512( seed(64 bytes) || hex_decode(bucketId) )            // 64 bytes
             // bucketId is a 24-hex-char string -> 12 raw bytes
             // GenerateFileBucketKey, crypto.ts:103-107

fileKey    = SHA512( bucketKey[0..32] || index(32 raw bytes) )[0..32]    // 32 bytes = AES-256 key
             // GenerateFileKey, crypto.ts:97-101

iv         = index[0..16]                                                // first 16 bytes of index
```
`GetFileDeterministicKey(key, data) = sha512.update(key).update(data).digest()` — plain SHA-512 of the concatenation, raw bytes, no HMAC (`crypto.ts:109-114`).

Do NOT confuse with `GenerateBucketKey`/`GetDeterministicKey` (`crypto.ts:14-24`), which hex-concatenates and truncates to 64 hex chars; that variant is only for AES-GCM file-name encryption on the bridge and is unused by the CLI.

Mnemonic validity is checked with `bip39.validateMnemonic` before upload (`uploadV2.ts:20-22`; else `UploadInvalidMnemonicError` "Invalid mnemonic received", code 11100) and before download (`ValidationService.validateMnemonic`, `network-facade.service.ts:24-26`; else `DownloadInvalidMnemonicError`, code 12100).

### 2.3 Index and IV
- Upload: `index = crypto.randomBytes(32)` (Node `crypto.randomBytes`; `ivSize` = 32) ; `iv = index.slice(0, 16)` (SDK 1.16.2 `dist/network/upload.js:15-17` single, `:50-52` multipart). A fresh random index per upload (also per thumbnail, per retry attempt).
- The index is sent to the bridge as 64 lowercase hex chars in the finish call (`index.toString('hex')`), validated client-side as hex of length 64 (`network/index.js:85-87`).
- Download: `index` comes back from `getDownloadLinks`; `iv = hex_decode(index)[0..16]`, `key = GenerateFileKey(mnemonic, bucketId, hex_decode(index))` (`sdk/src/network/download.ts:51-52`; `toBinaryData` is `Buffer.from`, `network-facade.service.ts:105`).

### 2.4 Content hash
`HashStream` (`inxt-js/src/lib/utils/streams/Hasher.ts`): streaming SHA-256 over the **ciphertext** (it sits after the cipher in the pipeline), then

```
hash = lowercase_hex( RIPEMD160( SHA256( all ciphertext bytes ) ) )      // 40 hex chars
```
(`Hasher.ts:35-41`, `uploadV2.ts:87`, `:137`). One hash for the whole file in both single and multipart mode. It is sent in `shards[0].hash`. **Downloads never verify it** (the CLI ignores `shards[].hash`).

### 2.5 Pseudo-code (upload)

```
fn upload(plaintext_stream, size, bucket_id, mnemonic, bridge_user, user_id) -> file_id:
    assert size > 0                               # InvalidUploadSizeError "Invalid size"
    assert bip39_valid(mnemonic)
    index = random(32); iv = index[0:16]
    key   = sha512(sha512(bip39_seed(mnemonic) || unhex(bucket_id))[0:32] || index)[0:32]
    cipher = AES_256_CTR(key, iv)                 # ONE cipher instance for the whole file
    hasher = SHA256()                             # over ciphertext, whole file
    if size > 100*1024*1024:                      # strictly greater
        parts = ceil(size / (15*1024*1024))
        r = POST /v2/buckets/{bucket}/files/start?multiparts={parts}
                 {"uploads":[{"index":0,"size":size}]}
        urls, uuid, UploadId = r.uploads[0]
        ct = cipher(plaintext) ; hasher.update(ct)
        slice ct into consecutive 15 MiB buffers (last one smaller), PartNumber 1..n
        PUT each slice to urls[PartNumber-1], <=10 in flight, collect ETag header
        POST /v2/buckets/{bucket}/files/finish
             {"index":hex(index),
              "shards":[{"hash":hex(ripemd160(hasher.final())),"uuid":uuid,
                         "UploadId":UploadId,
                         "parts":[{"PartNumber":1,"ETag":"..."},...]}]}     # sorted by PartNumber
    else:
        r = POST /v2/buckets/{bucket}/files/start?multiparts=1  (same body)
        url, uuid = r.uploads[0]
        PUT url  body = streaming ciphertext, Content-Length = size
        POST /v2/buckets/{bucket}/files/finish
             {"index":hex(index),"shards":[{"hash":...,"uuid":uuid}]}
    return response.id                            # 24-hex bridge file id == Drive "fileId"
```

### 2.6 Multipart specifics (crypto-relevant)
- Single cipher and single IV for the entire file; parts are just byte slices of the continuous ciphertext stream. No per-part IV, no per-part key, no per-part hash sent (`uploadV2.ts:106-148`, `multipart.ts:35-111`).
- Hash is over the whole ciphertext, same as single mode.
- Part boundaries are exactly `15 * 1024 * 1024` bytes of ciphertext; decrypting part k on its own means starting the counter at `iv + (k-1) * 15MiB / 16`.

### 2.7 Decrypt (`cli/src/services/crypto.service.ts:116-164`)

```
decryptStream(shard_streams[], key, iv, startOffsetByte?):
    if startOffsetByte (truthy, i.e. > 0):
        startOffset        = startOffsetByte % 16
        startBlockNumber   = (startOffsetByte - startOffset) / 16
        newIv = (BigInt(iv as 128-bit big-endian) + startBlockNumber) as 16-byte big-endian
                 // .toString(16).padStart(32,'0'); no mod 2^128 wrap handling
        decipher = AES_256_CTR(key, newIv)
        decipher.update(zeros(startOffset))        // discard keystream to reach intra-block offset
    else:
        decipher = AES_256_CTR(key, iv)
    encrypted = concatenate shard_streams in order (StreamUtils.joinReadableBinaryStreams)
    output    = decipher.update(chunk) for every chunk     // decipher.final() is never called (no-op for CTR)
```
One decipher spans all shards (so shards are a plain concatenation of one continuous ciphertext).

### 2.8 Version strings
- Drive file entry `encryptVersion: "03-aes"` = `EncryptionVersion.Aes03` (`sdk/src/drive/storage/types.ts:242-244`); sent on file creation and thumbnail creation. It is a label only; the CLI never branches on it when downloading.
- Bridge-side file `version` (from `getDownloadLinks`): must be truthy and `!== 1`, otherwise `FileVersionOneError("File version 1")` is thrown and the download fails (`sdk/src/network/download.ts:47-49`). The CLI has no v1 (legacy shard/mirror) fallback.

---

## 3. Upload flow (network level)

### 3.1 Pre-check: size limits (`cli/src/utils/upload.utils.ts:8-23`, called from `network-facade.service.ts:138`)
- `GET {DRIVE}/files/limits` (Bearer) via `UsageService.fetchLimits` (`cli/src/services/usage.service.ts:31-40`), cached in-process for 15 min (`cache.service.ts`, key `usage:fetchLimits`). Response `GetFileLimitsDto { versioning, maxUploadFileSize: number|null, photosAccess }` (`sdk/src/schema.ts:4446`).
- If `maxUploadFileSize` truthy and `size > maxUploadFileSize` → `Error("File is too big (<size> exceeds account upload limit of <limit>)")` (human sizes via `FormatUtils.humanFileSize`).
- Else if `size > 100 * 1024^3` → `Error("File is too big (more than 100 GB)")`.
- A failure of the limits request itself propagates (fails the upload).
- This runs for every `networkFacade.uploadFile`, including thumbnails.

### 3.2 Environment guards (`inxt-js/src/index.ts:135-147`)
`Mnemonic was not provided, please, provide a mnemonic` / `Missing param "bridgeUrl"` / `Bucket id was not provided`.

### 3.3 Mode selection (`uploadV2.ts:17,183-187`)
- `MULTIPART_THRESHOLD = 100 * 1024 * 1024`; multipart iff `fileSize > 104857600` (exactly 100 MiB → single PUT).
- Multipart: `partSize = 15 * 1024 * 1024`, `parts = Math.ceil(fileSize / partSize)` (`uploadV2.ts:107-108`). Smallest multipart upload = 7 parts.
- SDK guards (`network/index.js:70-82`): `fileSize <= 0` → `Invalid size`; `fileSize < 100MiB && parts > 1` → `File is too small for multipart upload`; non-integer/`<1` parts → `Invalid multipart value`.

### 3.4 Start upload
```
POST {NETWORK_URL}/v2/buckets/{bucketId}/files/start?multiparts={parts}     (parts = 1 for single)
Auth: Basic (+ lib: inxt-js)
Body: { "uploads": [ { "index": 0, "size": <fileSize> } ] }
Resp: { "uploads": [ { "index": number, "uuid": string, "url": string|null,
                       "urls": string[]|null, "UploadId"?: string } ] }
```
(1.16.2 `network/index.js:81,132-135`; types `network/types.d.ts` `StartUploadResponse`.) Only `uploads[0]` is used.
- Single: needs `url`, else `UrlNotReceivedFromNetworkError` "Url not received from network".
- Multipart: needs `urls` (else "Urls not received from network") and `UploadId` (else "UploadId not receievd from network" [sic]).

### 3.5 PUT of content
Done with **undici `request`**, not axios.

Single (`uploadV2.ts:30-46`):
```
PUT <presigned url>
Content-Type: application/octet-stream
Content-Length: <fileSize>
body: streaming ciphertext (PassThrough)
```
Success iff `statusCode === 200`; else `Error("Failed to upload file: <status> <body text>")`. No auth headers, no ETag use.

Multipart parts (`multipart.ts:8-28`):
```
PUT <urls[PartNumber-1]>
Content-Length: <part size>
body: Buffer (whole part in memory)
```
No Content-Type header. Success iff 200, else `Failed to upload part: <status> <body>`. `ETag` = response header `etag` `.toString()` verbatim (S3 returns it with surrounding double quotes; not stripped). Missing → `ETag header was not returned`.

Part scheduling (`multipart.ts:35-111`): `async.queue` with concurrency **10**; chunks read from the ciphertext stream are accumulated and cut at exactly 15 MiB; reading pauses while 10 uploads are running (`uploadQueue.unsaturated()`); the remainder (if `> 0` bytes) becomes the last part; results sorted ascending by `PartNumber`. First part error aborts (thrown after the read loop notices it). Memory: up to ~10 in-flight × 15 MiB buffers (+ one being assembled) per file.

### 3.6 Finish upload
```
POST {NETWORK_URL}/v2/buckets/{bucketId}/files/finish
Auth: Basic (+ lib: inxt-js)
Body (single):    { "index": "<64 hex>", "shards": [ { "hash": "<40 hex>", "uuid": "<uuid from start>" } ] }
Body (multipart): { "index": "<64 hex>", "shards": [ { "hash": "<40 hex>", "uuid": "...",
                    "UploadId": "...", "parts": [ { "PartNumber": 1, "ETag": "\"...\"" }, ... ] } ] }
Resp: BucketEntry { id, index, bucket, name, mimetype, created }
```
(1.16.2 `upload.js:25-30,63-68`; `network/index.js:83-112,142-145`.) Returned `id` is the `fileId`. Client-side validation: index hex/64 chars (`Invalid file index`), shard uuid matches v4 regex (`Invalid UUID`), multipart: `Missing UploadId` / `Missing parts`.

### 3.7 Progress, abort, retries
- `ProgressNotifier(fileSize, 2000, …)` emits `readBytes / totalBytes` (fraction 0..1, counted **after encryption, before the socket**) every **2000 ms** while `readBytes > 0` (`ProgressNotifier.ts`, `uploadV2.ts:177-181`). Callback signature `(progress, null, null)`. Files that finish in < 2 s produce no progress event.
- `abortSignal` is passed to the SDK POSTs, the stream pipeline and the undici PUTs. No server-side cleanup/abort-multipart call exists.
- No retry anywhere in the network upload path. (upload-folder retries the whole file — §5.)
- Single-mode errors get a `.context` `{bucketId, fileSize, user, crypto:{}}` attached (mnemonic included only for invalid-mnemonic errors) (`upload.js:32-43`); multipart errors do not.

---

## 4. `upload-file` command (`cli/src/commands/upload-file.ts`)

Aliases: `upload:file`. `enableJsonFlag = true` (global `--json`).

| Flag | Char | Type | Env | Notes |
|---|---|---|---|---|
| `--file` | `-f` | string | — | local path; prompted if missing |
| `--destination` | `-i` | string | — | destination folder **UUID**; `parse: parseEmpty` turns `""` into `" "` (`cli.utils.ts:310`) so an explicitly empty value means root without prompting |
| `--overwrite` | `-o` | boolean, default false | — | replace same-named file in destination |
| `--non-interactive` | `-x` | boolean | `INXT_NONINTERACTIVE` | never prompt; throw instead (`cli.utils.ts:87-96`) |
| `--debug` | | boolean | `INXT_DEBUG` | prints timing breakdown; error details to log |
| `--json` | | boolean | | oclif JSON mode |

No positional args.

Prerun hooks (both run before the command): `version_check` (client compatibility; may block) and `auth_check` (spinner "Checking credentials", `AuthService.getAuthDetails()` — may refresh token — then `SdkManager.init({token})`, DB init) (`cli/src/hooks/prerun/*.ts`).

Flow:
1. `ConfigService.readUser()`; none → `MissingCredentialsError` "Missing credentials, please login first" (`:46-47`).
2. File path (`:186-206`, `CLIUtils.getValueFromFlag` `cli.utils.ts:105-143`): validate with `validateFileExists` (`fs.stat(path).isFile()`, follows symlinks). Flag invalid + non-interactive → `NotValidFileError`; flag invalid + interactive → prints `⚠ Error: <msg>` then prompts; flag missing + non-interactive → `No file flag has been provided`. Prompt text: `What is the path to the file on your computer?`, up to 3 attempts (warning `<msg>, please type it again` between).
3. `stat(filePath)`; `fileInfo = path.parse(filePath)`; `plainName = fileInfo.name` (basename without last extension), `fileType = fileInfo.ext.replaceAll('.', '')` (last extension without dot; `""` if none). Examples: `a.tar.gz` → name `a.tar`, type `gz`; `.bashrc` → name `.bashrc`, type `""`; `README` → name `README`, type `""`.
4. Destination (`cli.utils.ts:145-176`): prompt `What is the destination folder id? (leave empty for the root folder)`; validator `uuid.validate` (any valid UUID), error `Folder UUID is not valid (it must be a valid v4 UUID)`; empty allowed. Empty → `user.rootFolderId` from stored credentials (`fallbackToRootFolderIdIfEmpty`, `cli.utils.ts:331-337`; `auth.service.ts:206-212`). The destination folder is not checked for existence up front.
5. If `--overwrite`: `findExistentFile(destUuid, {plainName, type})` (`drive-file.service.ts:59-87`) → `POST {DRIVE}/folders/content/{folderUuid}/files/existence` body `{ "files": [ { "plainName": "...", "type": "..." } ] }` → `{ existentFiles: DriveFileData[] }`; first element (or none). Without `--overwrite` **no duplicate check is made**.
6. Spinner `Preparing Network` → `prepareNetwork(user)` (local only) → `done ✓`.
7. Progress bar `Uploading file [{bar}] {percentage}%` (cli-progress `shades_classic`, `noTTYOutput` when stdin is not a TTY; not created under `--json`), `start(100, 0)`.
8. If `stats.size > 0`: `createReadStream(filePath)`; `fileId = await networkFacade.uploadFile({ from, size, bucketId: user.bucket, progressCallback: p => bar.update(p * 100 * 0.99), abortSignal })` (§3). **Quirk**: the `process.on('SIGINT', …abort; exit(1))` handler is registered *after* the awaited upload has completed (`:107-118`), so Ctrl-C during the upload never triggers the abort controller (default SIGINT termination applies).
   If size is 0: no network call at all, `fileId` stays `undefined`.
9. Drive entry. Payload (`:124-134`):
   ```json
   {
     "plainName": "<name without ext>",
     "type": "<ext or empty string>",
     "size": <bytes, number>,
     "folderUuid": "<destination uuid>",
     "fileId": "<bridge id>",            // key omitted entirely when size == 0 (undefined dropped by JSON)
     "bucket": "<user.bucket>",
     "encryptVersion": "03-aes",
     "creationTime": "<stats.birthtime ISO-8601 UTC, ms precision>",
     "modificationTime": "<stats.mtime ISO-8601 UTC>"
   }
   ```
   Not sent: `name` (encrypted name), `date`, `folderId`. Schema `CreateFileDto` (`sdk/src/schema.ts:4373`): required `bucket, encryptVersion, folderUuid, size, plainName`; optional `fileId` ("required when size > 0, must not be provided when size = 0"), `type, modificationTime, date, creationTime`.
   - New file: `POST {DRIVE}/files` with that body (`createFileEntryByUuid`, `sdk/src/drive/storage/index.ts:520-522`) → `FileDto`.
   - Overwrite of an existing file: `PUT {DRIVE}/files/{existingUuid}` with body **only** `{ "fileId": "<new id or \"\">", "size": <bytes> }` (`drive-file.service.ts:33-38`; `replaceFile`, `storage/index.ts:857-859`). `modificationTime` (allowed by `ReplaceFileDto`) is NOT sent; name/type/times/folder are not updated. For a 0-byte replacement `fileId` is sent as `""`. The old bridge object is not deleted by the CLI.
   - `--overwrite` with no existing match silently behaves as a normal create.
10. Thumbnail: `tryUploadThumbnail({input: filePath, fileType, bucket, fileUuid: created.uuid, networkFacade, size})` — awaited, never throws (§7).
11. Bar → 100, stop. If `--debug`, prints
    `Network upload: HH:MM:SS.mmm (X.XX MB/s)\nDrive upload: …\nThumbnail: …\n` (`upload.utils.ts:43-62`).
12. Success line (green, `✓ ` prefix): `File uploaded successfully in <HH:MM:SS.mmm>, view it at <DRIVE_WEB_URL>/file/<uuid>` (verb `overwritten` when an existing file was replaced). Duration = networkUpload + driveUpload + thumbnailUpload timers.

`--json` success object (printed by oclif because `run` returns it):
```json
{ "success": true, "message": "File uploaded successfully in … view it at …",
  "file": { "itemType": "file", "name": "<plainName>", "uuid": "…", "size": <FileDto.size as returned (string per schema)>,
            "bucket": "…", "createdAt": "…", "updatedAt": "…", "fileId": "…"|null, "type": "…"|null,
            "status": "EXISTS", "folderUuid": "…", "creationTime": "…", "modificationTime": "…",
            "plainName": "<same as name>" } }
```
(`DriveFileItem` built at `drive-file.service.ts:14-28`; for create, `name` = the request's `plainName`; for replace, `name` = response `plainName ?? ''`. Dates are JS `Date`s → ISO strings.)

Errors (`catch`, `:174-184` → `CLIUtils.catchError`, `cli.utils.ts:265-308`): message = `error.message` + ` [<API response body message>]` when the API returned one (array messages joined with `, `); client-version-unsupported gets a special message. Human: red `⚠ Error: <message> (requestId: <id>)`. JSON: single-line `{"success":false,"message":"…","command":"upload-file","requestId":"…"?,"code":"CLIENT_VERSION_UNSUPPORTED"?}` via `console.log`. Exit code 1.

Duplicate name without `--overwrite`: whatever `POST /files` returns (the code treats HTTP 409 / "already exists" as the conflict signal elsewhere, `errors.utils.ts:34-39`) is surfaced as an error **after** the content was already uploaded to the network (orphaned bridge object). Exact server response UNVERIFIED.

---

## 5. `upload-folder` command (`cli/src/commands/upload-folder.ts`, `services/network/upload/*`, `services/local-filesystem/*`)

Aliases: `upload:folder`. Flags: `--folder/-f` (local dir; prompt `What is the path to the folder on your computer?`, validator `fs.stat().isDirectory()`, error `NotValidDirectoryError`), `--destination/-i` (as upload-file), common flags. **No `--overwrite`.**

Flow (`upload-facade.service.ts:12-75`):
1. Credentials check, folder path, destination (root fallback) as in upload-file.
2. Progress bar `Uploading folder [{bar}] {percentage}%` started at 0/100.
3. `Preparing Network` (local).
4. **Scan** (`local-filesystem.service.ts`): recursive from `localPath`; `parentPath = dirname(localPath)`; each node's `relativePath = path.relative(parentPath, node)` — so every relative path starts with the uploaded folder's own name, and the root folder itself is the first `folders` entry.
   - Regular file with `size > 0` → file node `{ name: path.parse(p).name (no extension), absolutePath, relativePath, size }`.
   - **Zero-byte files are skipped entirely** (not uploaded, not counted) (`:33`).
   - Directory → folder node `{ name: basename }`, pushed before its children are scanned (parents always precede descendants in the array; sibling order is whatever concurrent `Promise.all` recursion yields). Empty directories ARE created.
   - Directory entries that are **symlinks are filtered out** (`!e.isSymbolicLink()` on dirents, `:54`). (The root path itself is `stat`ed, so a symlinked root is followed.)
   - Hidden/dot files and folders are included. No ignore rules. Other types (sockets, devices) ignored.
   - Any error on a path → `logger.warn("Error scanning path …  - skipping...")` (log file) and contributes 0.
   - Result `{folders, files, totalItems = folders+files, totalBytes}`. With `--debug`: `✓ Scanned folder <path>: found N items, total size B bytes.`
5. **Create folders** (`upload-folder.service.ts:11-43`): strictly sequential, in scan order. Parent uuid = destination if `dirname(relativePath) === '.'`, else `folderMap.get(dirname)`; missing parent → `logger.warn("Parent folder not found for …, skipping...")` and skip. Each success → `folderMap.set(relativePath, uuid)`, `itemsUploaded++`, progress emit.
   - Request: `POST {DRIVE}/folders` body `{ "plainName": "<basename>", "parentFolderUuid": "<uuid>" }` (`storage/index.ts:103-114`) → `CreateFolderResponse` (uses `.uuid`).
   - Retry (`:45-84`, constants `upload.types.ts:64-66`): `MAX_RETRIES = 2` → up to **3 attempts**, delays `DELAYS_MS = [500, 1000, 2000]` → 500 ms then 1000 ms (2000 is never used). `--debug` warning `Failed to create folder '<n>', retrying in <d>ms... (attempt i/3)`.
   - Already exists (`error.message` contains `already exists` OR `error.status === 409`) → `logger.warn("Folder <n> already exists, skipping...")`, returns null: the folder is **not** added to the map, so its entire subtree is skipped (no merge into existing remote folders).
   - Client-version-unsupported (`error.data.errorCode === 'CLIENT_VERSION_UNSUPPORTED'`) → rethrown immediately (stops everything).
   - Final failure → prints `⚠ Error: Failed to create folder '<n>' after 3 attempts` and **throws** (aborts the command).
6. If `folderMap.size === 0` → `Error("Failed to create folders, cannot upload files")` (this is what happens when the root folder name already exists in the destination).
7. `sleep(500)` ms (comment: mitigates PB-1446, a backend consistency issue).
8. **Upload files** (`upload-file.service.ts:23-73`): files split into consecutive batches of `MAX_CONCURRENT_UPLOADS = 10`; each batch is `Promise.allSettled` and must fully finish before the next starts (fixed batches, not a sliding window). Per file: parent uuid = destination if `dirname(relativePath)` is `.`/`''` else `folderMap.get(dirname)`; missing → skipped (warning only with `--debug`).
   `uploadFileWithRetry` (`:75-177`), per attempt:
   - `stat` again; `fileType = extname(abs).replaceAll('.', '')`.
   - if size > 0: `network.uploadFile({from: createReadStream, size, bucketId: user.bucket, progressCallback: noop})` — no abort signal, no per-file progress.
   - `POST {DRIVE}/files` with the same payload shape as upload-file (`plainName = file.name`, `folderUuid = parent`, `creationTime = birthtime`, `modificationTime = mtime`).
   - if size > 0: `tryUploadThumbnail(...)`.
   - `--debug`: `✓ Uploaded '<name>' (<human size>)` + timing breakdown.
   - Errors: already-exists/409 → `logger.info("File <name> already exists, skipping...")`, return null (no retry; content already uploaded is orphaned). Client-version-unsupported → rethrow. Otherwise retry with the same 3-attempt / 500 ms / 1000 ms policy, re-uploading the content from scratch with a new index each time; after the last attempt prints `⚠ Error: Failed to upload file '<name>' after 3 attempts` and returns null — **the command continues and still exits 0**.
   - On success: `bytesUploaded += size`, `itemsUploaded++`; progress emitted after every file (success or failure).
   - After each batch: if any rejection is a client-version-unsupported error it is rethrown (early stop). Other rejections cannot occur (all caught).
9. Progress formula (`upload-facade.service.ts:33-39`): `percentage = floor((itemsUploaded/totalItems * 0.5 + bytesUploaded/totalBytes * 0.5) * 100)`. If `totalBytes === 0` (only empty dirs) this is `NaN`.
10. Result: `rootFolderId = folderMap.get(basename(localPath)) ?? ''`, `totalBytes` = bytes of successfully uploaded files, `uploadTimeMs`.
11. Output: `✓ Folder uploaded in <ms>ms, view it at <DRIVE_WEB_URL>/folder/<rootFolderId> (<totalBytes> bytes)`.

`--json`: **`run` returns nothing**, and `this.log` is suppressed in JSON mode, so a successful `upload-folder --json` prints no JSON at all (oclif only prints when the result is truthy: `@oclif/core/lib/command.js:192`). Errors print the standard `{"success":false,…}` line.

No summary of failed/skipped items is produced; failures are only visible as per-file error lines (and in the log file).

Edge (derived, not executed — UNVERIFIED): `--folder .` gives the root node `relativePath = ''` and `name = '.'`, so a remote folder literally named `.` is attempted and children resolve their parent to the destination folder rather than to it.

---

## 6. `download-file` command (`cli/src/commands/download-file.ts`)

Aliases: `download:file`. Flags: `--id/-i` (file UUID), `--directory/-d` (local dir; `parseEmpty`), `--overwrite/-o` (boolean, default false), common flags. No range/offset flag, no output-filename flag.

Flow:
1. Directory first (`:155-176`): prompt `Where would you like to download the file? (Enter the local folder path on your computer)`; validator `isDirectory`; may be empty → `.` (cwd).
2. File id (`:133-153`): prompt `What is the file id you want to download?`; validator `uuid.validate`; error `File UUID is not valid (it must be a valid v4 UUID)`.
3. Spinner `Getting file metadata` → `GET {DRIVE}/files/{uuid}/meta` (Bearer) (`storage/index.ts:240-251`, `drive-file.service.ts:96-107`). Mapped by `DriveUtils.driveFileMetaToItem` (`cli/src/utils/drive.utils.ts:25-42`): `name = plainName`, `size = Number(size)` (non-finite → 0), `bucket`, `fileId`, `type`, times. Missing `uuid` → `ServiceUnavailableError("Unusable file metadata received from the API")`. `status !== 'EXISTS'` (trashed/deleted) → `NotFoundError("File with uuid <uuid> not found")`.
4. Output path (`:188-212`): filename = `name + "." + type` if `type` non-empty else `name` (`path.format({name, ext})`); `downloadPath = path.join(directory, filename)`. `fs.access(directory, W_OK)`. If the path exists, is a regular file and `--overwrite` not set → `Error("File already exists, use --overwrite flag to overwrite it")`. (If it exists and is a directory, no error here; the later write fails.) No sanitising of the remote name.
5. Progress bar `Downloading file [{bar}] {percentage}%`.
6. `size === 0` → `fs.writeFile(downloadPath, '')`; no network call.
7. Otherwise: `fileId` must be truthy else `NotValidFileIdError("FileId is not valid")`; `AuthService.getAuthDetails()` again; `Preparing Network`; `createWriteStream(downloadPath)` (truncates existing file immediately); then `networkFacade.downloadToStream(driveFile.bucket, mnemonic, driveFile.fileId, driveFile.size, writable, undefined, { abortController, progressCallback })`.
   - **Bucket = the file's own `bucket` from metadata**, not `user.bucket`; that bucket id is used both in the URL and in key derivation. Credentials/mnemonic are the user's.
8. Inside `downloadToStream` → SDK `downloadFile` (`sdk/src/network/download.ts:21-74`):
   1. validate mnemonic.
   2. ```
      GET {NETWORK_URL}/buckets/{bucketId}/files/{fileId}/info
      Auth: Basic, plus header  x-api-version: 2
      Resp: { bucket, index: "<64 hex>", created, version?: number, size: number,
              shards: [ { index: number, size: number, hash: string, url: string } ] }
      ```
      (note: no `/v2` prefix on this path; `sdk/src/network/index.ts:199-214`).
   3. `version` falsy or 1 → `FileVersionOneError`.
   4. `iv`, `key` per §2.3. Shards sorted ascending by `index`.
   5. `downloadFile(downloadables)` callback (`network-facade.service.ts:78-96`): for each shard sequentially, `axios.get(shard.url, { responseType: 'stream', headers: { range: undefined } })` (`download.service.ts:15-25`) — plain GET to the presigned URL, no auth headers, global axios instance (no interceptors), no timeout. Each response is wrapped into a web `ReadableStream`. All shard requests are opened (headers received) before any decryption starts. Abort is only checked between shards (`Download aborted`); the abort controller is NOT wired into axios.
   6. `decryptFile` callback (`:63-76`): `CryptoService.decryptStream(streams, key, iv, undefined)` then `await fileStream.pipeTo(writable)`.
9. **No integrity check**: neither the shard `hash` nor the total size is verified; response status handling is axios default (non-2xx rejects).
10. Writable adapter (`cli/src/utils/stream.utils.ts:20-27`): `write(chunk) { writeStream.write(chunk) }` — return value ignored (no backpressure), no `close`/`end()` handler, no error listener on the fs stream.
11. `fs.utimes(downloadPath, atime = now, mtime = driveFile.modificationTime ?? driveFile.updatedAt)`, errors swallowed (`:108-112`). Because the fs write stream is never ended/awaited, queued writes may still land after `utimes` and reset mtime (derived from code; UNVERIFIED at runtime).
12. Bar → 100; `✓ File downloaded successfully to <downloadPath>`.

Progress: axios `onDownloadProgress` `loaded` bytes (per shard request, encrypted bytes) → `Math.round(loaded / size * 100)` (`network-facade.service.ts:57-61`) → `bar.update(pct * 0.99)`.

SIGINT: handler registered before awaiting (`:100-103`): `abortable.abort('SIGINT received'); process.exit(1)` — a partial file is left on disk.

`--json` success: `{ "success": true, "message": "File downloaded successfully to <path>", "file": <DriveFileItem: itemType, uuid, status, folderUuid, size, name, bucket, createdAt, updatedAt, creationTime, modificationTime, fileId, type> }`.

Errors: as §4 (`command: "download-file"`). SDK download errors carry `.context {bucketId, fileId, user, crypto:{}}`.

### Range support (exists in the engine, not exposed by this command)
`downloadToStream(..., rangeOptions)` (`network-facade.service.ts:50,63-73,79-81,91`): `RangeOptions { range: "<raw header string>", rangeSize, totalFileSize, parsed: {start,end} }` built by `NetworkUtils.parseRangeHeader` (`network.utils.ts:82-114`; single `bytes` range only; multi-range → 400, unsatisfiable → 416). The raw `Range` header is forwarded verbatim to the shard URL and the decipher is positioned with `parsed.start` (§2.7). Ranged download of a multi-shard file throws `Multi-Part Download with Range-Requests is not implemented`. Used by the WebDAV GET handler (outside this document); `download-file` always passes `undefined`.

---

## 7. Thumbnails (`cli/src/services/thumbnail.service.ts`, `cli/src/utils/thumbnail.utils.ts`)

- When: after the Drive file entry exists, for `upload-file` (always called; internally requires `input && size > 0`) and each `upload-folder` file with size > 0.
- Eligibility `isImageThumbnailable(fileType, size)` (`thumbnail.utils.ts:28-37`): `0 < size <= 128 * 1024 * 1024` and `fileType.trim().toLowerCase()` ∈ `{jpg, jpeg, png, webp, gif, tif, tiff}`. (bmp/heic/eps/raw are listed in a map but NOT in the thumbnailable set.) No PDF/video thumbnails.
- Generator: `sharp` — an **optionalDependency** (`cli/package.json` `optionalDependencies.sharp = 0.35.5`), lazily `import('sharp')`; if it cannot be loaded, generation returns `undefined` and no thumbnail is made, silently (`thumbnail.service.ts:9-20,62-76`).
  ```js
  sharp(inputPathOrBuffer, { failOn: 'none' })
    .resize({ height: 300, width: 300, fit: 'inside' })
    .png({ quality: 100 })
    .toBuffer()
  ```
  i.e. PNG, aspect ratio preserved, bounded by 300×300. No `withoutEnlargement`, so smaller images are scaled up (sharp default; UNVERIFIED by execution). Animated GIF/multi-page TIFF → first frame/page (sharp default; UNVERIFIED).
- Content upload: `networkFacade.uploadFile({ from: Readable.from(buffer), size: buffer.length, bucketId: user.bucket, progressCallback: noop })` — a completely ordinary encrypted upload (§2/§3): its own random index, key derived from the **user's bucket**, includes the `/files/limits` check (cached).
- Entry creation: `POST {DRIVE}/files/thumbnail` (Bearer) (`storage/index.ts:528-539`), body:
  ```json
  { "fileUuid": "<drive file uuid>", "maxWidth": 300, "maxHeight": 300, "type": "png",
    "size": <thumbnail bytes>, "bucketId": "<user.bucket>", "bucketFile": "<thumbnail bridge fileId>",
    "encryptVersion": "03-aes" }
  ```
  `maxWidth`/`maxHeight` are the constants 300/300, not the real output dimensions. Response `Thumbnail`/`ThumbnailDto` (ignored).
- Failure behaviour (`tryUploadThumbnail`, `:78-104`): whole operation raced against a **30000 ms** timeout (`Thumbnail upload timeout`; the underlying work is not cancelled); any error → `ErrorUtils.report` → `logger.error("[REPORTED_ERROR]: …")` (log file under `~/.internxt-cli/logs`), never surfaces to the user, never fails the upload. In `upload-file` the time spent is included in the reported duration.
- No env/flag kill switch exists in upstream. Downloading/reading thumbnails is not implemented in the CLI.

---

## 8. Consolidated endpoint table (this document)

Drive base = `DRIVE_NEW_API_URL` (`https://gateway.internxt.com/drive`); Network base = `NETWORK_URL` (`https://gateway.internxt.com/network`).

| # | API | Method + path | Auth | Request | Response (fields used) | Used by | Source |
|---|---|---|---|---|---|---|---|
| 1 | Drive | `GET /files/limits` | Bearer | — | `maxUploadFileSize` | every network upload (cached 15 min) | `sdk/src/drive/storage/index.ts:990-992` |
| 2 | Drive | `POST /folders/content/{folderUuid}/files/existence` | Bearer | `{files:[{plainName,type}]}` | `existentFiles[0]` | upload-file `--overwrite` | `storage/index.ts:895-906` |
| 3 | Drive | `POST /files` | Bearer | `CreateFileDto` (§4 step 9) | `FileDto` (`uuid,size,bucket,createdAt,updatedAt,fileId,type,status,folderUuid,creationTime,modificationTime`) | upload-file, upload-folder | `storage/index.ts:520-522` |
| 4 | Drive | `PUT /files/{uuid}` | Bearer | `{fileId,size}` | `FileDto` | upload-file `--overwrite` hit | `storage/index.ts:857-859` |
| 5 | Drive | `POST /files/thumbnail` | Bearer | §7 body | ignored | thumbnails | `storage/index.ts:528-539` |
| 6 | Drive | `POST /folders` | Bearer | `{plainName,parentFolderUuid}` | `uuid` | upload-folder | `storage/index.ts:103-114` |
| 7 | Drive | `GET /files/{uuid}/meta` | Bearer | — | `FileMeta` (`uuid,status,folderUuid,size,plainName,bucket,fileId,type,createdAt,updatedAt,creationTime,modificationTime`) | download-file | `storage/index.ts:240-251` |
| 8 | Network | `POST /v2/buckets/{bucketId}/files/start?multiparts={n}` | Basic (+`lib: inxt-js`) | `{uploads:[{index:0,size}]}` | `uploads[0].{uuid,url,urls,UploadId}` | uploads, thumbnails | sdk 1.16.2 `dist/network/index.js:132-135` (= `sdk/src/network/index.ts:164-172`) |
| 9 | Storage (presigned) | `PUT <url>` | none (presigned) | ciphertext; `Content-Type: application/octet-stream`, `Content-Length` | status 200 | single upload | `inxt-js/src/lib/core/upload/uploadV2.ts:30-46` |
| 10 | Storage (presigned) | `PUT <urls[i]>` | none | 15 MiB ciphertext slice; `Content-Length` | status 200 + `ETag` header | multipart upload | `inxt-js/src/lib/core/upload/multipart.ts:8-28` |
| 11 | Network | `POST /v2/buckets/{bucketId}/files/finish` | Basic (+`lib: inxt-js`) | `{index,shards:[{hash,uuid[,UploadId,parts]}]}` | `id` | uploads, thumbnails | sdk 1.16.2 `dist/network/index.js:142-145` |
| 12 | Network | `GET /buckets/{bucketId}/files/{fileId}/info` | Basic + `x-api-version: 2` | — | `index,version,size,shards[].{index,url}` | download-file | `sdk/src/network/index.ts:199-214` |
| 13 | Storage (presigned) | `GET <shard.url>` | none | optional `Range` | ciphertext stream | download-file | `cli/src/services/network/download.service.ts:15-25` |

Not called by this document: network `DELETE /v2/buckets/{b}/files/{id}`, any "abort multipart", `POST /files/check-size-limit`, `/storage/file` (legacy create), folder existence check.

---

## 9. Notable behaviours

1. Two SDK versions are in play: uploads go through inxt-js's nested SDK 1.16.2 and add a `lib: inxt-js` header; downloads use the CLI's SDK and add `x-api-version: 2`.
2. Network Basic password is `sha256hex(userId)` where `userId` is the login response's `userId` string (UTF-8 bytes), username is `bridgeUser`.
3. Bucket id is **hex-decoded** before hashing into the bucket key; `index` is hashed as 32 raw bytes; only the first 32 bytes of the 64-byte bucket key are used.
4. IV = first 16 bytes of the 32-byte index; the other 16 bytes only influence the key.
5. Hash = RIPEMD160(SHA256(ciphertext)), whole file, also for multipart; never verified on download.
6. Multipart iff size **>** 100 MiB; part size 15 MiB; ≤10 concurrent part PUTs; ETags passed through verbatim; parts sorted by PartNumber.
7. PUTs must answer exactly 200.
8. Upload progress is a 0..1 fraction emitted every 2 s (measured post-encryption, pre-socket); upload-file scales to 0–99 % and jumps to 100 at the end. Download progress scales `round(loaded/size*100) * 0.99`.
9. Zero-byte files: `upload-file` creates a Drive entry with no `fileId` key and no network upload; `upload-folder` **skips them completely**; `download-file` writes an empty file without touching the network.
10. `plainName` = basename minus last extension; `type` = last extension without dot (empty string when none, still sent). Download name = `plainName` + `.` + `type` when type is non-empty.
11. `creationTime` = fs birthtime, `modificationTime` = fs mtime (ISO-8601 with ms, UTC `Z`). `date` and encrypted `name` are never sent.
12. `--overwrite` on upload = existence lookup + `PUT /files/{uuid}` with only `{fileId, size}`; timestamps and name unchanged; old content not deleted from the network. Without it, no duplicate pre-check.
13. `upload-folder` never merges: an existing remote folder (409/"already exists") causes that whole subtree to be skipped; an existing root name aborts with `Failed to create folders, cannot upload files`. Existing files are skipped silently (log file only).
14. `upload-folder`: folders sequential; files in fixed batches of 10; per-item 3 attempts (500 ms, 1000 ms); folder failure aborts, file failure only prints and the command still succeeds; client-version-unsupported stops immediately; 500 ms pause between folder and file phases; symlinks inside the tree ignored; hidden files included.
15. `upload-folder --json` prints nothing on success.
16. Content is uploaded to the network **before** the Drive entry is created, so any Drive-side failure (duplicate, quota 402, etc.) leaves an orphaned bridge object; retries re-upload with a new index.
17. Downloads use the **file's** bucket for URL and key derivation, with the user's credentials and mnemonic.
18. Bridge files with `version` missing/1 cannot be downloaded (`File version 1`).
19. Download writes directly to the final path (truncating on open), leaves partial files on failure/abort, sets mtime to `modificationTime ?? updatedAt` best-effort.
20. Upload `SIGINT` abort handler in `upload-file` is installed only after the upload finished (ineffective).
21. Thumbnails: only jpg/jpeg/png/webp/gif/tif/tiff ≤ 128 MiB, PNG ≤300×300 `fit: inside`, uploaded as a normal encrypted file to the user's bucket, registered with constant `maxWidth/maxHeight = 300`, 30 s budget, failures silent, and entirely absent when `sharp` is not installed.
22. The Drive client's configured 429 retry (`maxRetries: 3`) appears inert because the thrown error type carries no headers (§1.1) — UNVERIFIED at runtime.

## 10. Items not verifiable from client code (UNVERIFIED)
- Server responses for duplicate names on `POST /files` (assumed 409 / message containing "already exists" from the client-side detector), quota errors (schema documents 402), and for `PUT /files/{uuid}` with `fileId: ""`.
- Whether presigned URLs point at the gateway or directly at object storage, and their expiry.
- undici default header/body timeouts for the PUTs.
- sharp defaults (upscaling of small images, first-frame handling).
- Runtime effect of the unflushed write stream on the final mtime (§6 step 11) and of the retry no-op (§1.1).
