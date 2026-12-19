//! upload-file and download-file. Fully streaming — never holds a whole file in RAM.

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rand::RngExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::auth;
use internxt_core::api::DriveApi;
use internxt_core::config;
use internxt_core::crypto::{self, Ctr};
use internxt_core::models::DriveFileData;
use internxt_core::network::NetworkApi;
use internxt_core::transfer::{
    create_folder_with_retry, upload_file_to_network, upload_stream_to_network,
};

const MAX_CONCURRENT_FILE_UPLOADS: usize = 10;

/// How many names go into a single `POST /folders/content/{uuid}/files/existence`
/// request (the `--overwrite` pre-flight). Mirrors drive-web's `getFilesByBatchs`
/// BATCH_SIZE for the very same endpoint, so a folder holding thousands of files
/// is checked in a handful of requests instead of one enormous body.
const DUPLICATE_CHECK_BATCH: usize = 200;

fn to_rfc3339(t: SystemTime) -> String {
    let dt: DateTime<Utc> = t.into();
    dt.to_rfc3339()
}

/// Derive the `(stem, extension)` a file/stdin upload will be stored under.
///
/// `explicit_name`, when set, is a user-supplied opaque Drive name (e.g. `--name`),
/// not a filesystem path — it's validated to reject a `/` before being split, so a
/// name like `"a/b"` errors instead of silently splitting to just `"b"`.
/// `fallback_path` is only used when `explicit_name` is absent, and is always a
/// genuine filesystem path (e.g. `--file`'s path), so its last component is
/// split as-is. Both go through [`crate::paths::split_file_name`].
fn derive_name_parts(explicit_name: Option<&str>, fallback_path: &Path) -> Result<(String, String)> {
    if let Some(n) = explicit_name {
        crate::paths::validate_name(n)?;
    }
    let name_path = explicit_name.map(Path::new).unwrap_or(fallback_path);
    match name_path.file_name().and_then(|s| s.to_str()) {
        Some(n) => Ok(crate::paths::split_file_name(n)),
        None => Ok(("file".to_string(), String::new())),
    }
}

/// The Drive `type` a local path is stored under: its extension without the dot,
/// or `""` for an extensionless file. Kept in one place because the `--overwrite`
/// pre-flight has to ask about exactly the `(plainName, type)` pair the upload
/// itself will send — look it up under a different type and the collision is
/// missed, so the create fails with a 409 instead of replacing.
fn drive_file_type(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .map(|n| crate::paths::split_file_name(n).1)
        .unwrap_or_default()
}

/// The `(plain name, type)` key a `check_duplicate_files` record answers under.
/// Mirrors drive-web's matching rule: same plain name *and* same type is the
/// same file. `None` for a record with no usable name at all.
fn existing_file_key(record: &DriveFileData) -> Option<(String, String)> {
    let name = record.plain_name.clone().or_else(|| record.name.clone())?;
    Some((name, record.file_type.clone().unwrap_or_default()))
}

/// Group `(destination folder uuid, plain name, type)` triples into the requests
/// the `--overwrite` pre-flight will actually make: one per destination folder,
/// split into [`DUPLICATE_CHECK_BATCH`]-sized batches. Folders keep their
/// first-seen order so the requests follow the scan order.
///
/// This is what makes `upload folder` cheap: it creates many names at once, and
/// the existence endpoint takes a list, so a whole folder costs one request
/// rather than one per file.
fn plan_duplicate_checks(files: &[(String, String, String)]) -> Vec<(String, Vec<(String, String)>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for (folder, name, file_type) in files {
        groups
            .entry(folder.clone())
            .or_insert_with(|| {
                order.push(folder.clone());
                Vec::new()
            })
            .push((name.clone(), file_type.clone()));
    }
    order
        .into_iter()
        .flat_map(|folder| {
            let names = groups.remove(&folder).unwrap_or_default();
            names
                .chunks(DUPLICATE_CHECK_BATCH)
                .map(|batch| (folder.clone(), batch.to_vec()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Look up which of `files` — `(destination folder uuid, plain name, type)` —
/// already exist in Drive, one batched request per destination folder. The
/// answer is keyed the same way; each value is the uuid of the entry an
/// `--overwrite` upload would replace in place.
///
/// Runs *before* any bytes go out, so a lookup failure costs nothing.
async fn find_existing_files(
    api: &DriveApi,
    token: &str,
    files: &[(String, String, String)],
) -> Result<HashMap<(String, String, String), String>> {
    let mut found = HashMap::new();
    for (folder, batch) in plan_duplicate_checks(files) {
        let pairs: Vec<(&str, &str)> = batch.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect();
        let existing = api
            .check_duplicate_files(token, &folder, &pairs)
            .await
            .with_context(|| format!("checking for existing files in folder {folder}"))?;
        for record in &existing {
            // Same rule as `find_overwrite_target`: never replace a trashed entry.
            if !record.is_live() {
                continue;
            }
            if let Some((name, file_type)) = existing_file_key(record) {
                found.insert((folder.clone(), name, file_type), record.uuid.clone());
            }
        }
    }
    Ok(found)
}

/// Upload a local file to Internxt Drive (streaming; single-part or multipart).
/// With `use_stdin`, the body is read from stdin instead of `file_path`; `name`
/// supplies the Drive name (required) and `size_hint` the byte length (optional).
/// With `overwrite`, an existing file of the same name in the destination folder
/// is replaced in place instead of the create failing on the name clash.
#[allow(clippy::too_many_arguments)]
pub async fn upload_file(
    file_path: Option<&str>,
    destination: Option<&str>,
    dest_path: Option<&str>,
    use_stdin: bool,
    name: Option<&str>,
    size_hint: Option<u64>,
    overwrite: bool,
    limit_args: &crate::upload_limit::UploadLimitArgs,
) -> Result<()> {
    if use_stdin && file_path.is_some() {
        return Err(anyhow!("Provide either --file or --stdin, not both"));
    }

    let creds = auth::get_auth_details().await?;
    let limit = crate::upload_limit::resolve(limit_args, &creds).await?;

    let folder_uuid = {
        let api = DriveApi::for_credentials(&creds);
        crate::paths::resolve_destination_opt(
            &api,
            &creds.token,
            creds.root_folder(),
            destination,
            dest_path,
            crate::paths::Expect::Folder,
        )
        .await?
        .unwrap_or_else(|| creds.root_folder().to_string())
    };

    if use_stdin {
        return upload_from_stdin(&creds, name, size_hint, &folder_uuid, overwrite, limit).await;
    }

    let file_path = file_path.ok_or_else(|| anyhow!("Provide --file <PATH> or --stdin"))?;
    let path = Path::new(file_path);
    let meta = std::fs::metadata(path).map_err(|_| anyhow!("File not found: {file_path}"))?;
    if !meta.is_file() {
        return Err(anyhow!("Not a file: {file_path}"));
    }
    let size = meta.len();
    limit.check(size)?;

    let (stem, file_type) = derive_name_parts(name, path)?;
    // Looked up before the network upload, like upstream, so a lookup failure costs nothing.
    let existing = find_overwrite_target(&creds, &folder_uuid, &stem, &file_type, overwrite).await?;

    let mut file_id = String::new();

    if size > 0 {
        let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
        crate::output::status("Preparing network...");
        let pb = crate::output::progress_bar(size, "Uploading");
        let sink = crate::output::CountingSink::new(&pb);
        file_id = crate::retry::retry_transient(
            || upload_file_to_network(&net, creds.bucket(), creds.mnemonic(), path, size, Some(sink.attempt())),
            |n, e| {
                sink.rewind();
                pb.println(format!("Upload failed, retrying (attempt {}): {e:#}", n + 1));
            },
        )
        .await?;
        pb.finish_and_clear();
    }

    let creation = to_rfc3339(meta.created().unwrap_or_else(|_| SystemTime::now()));
    let modification = to_rfc3339(meta.modified().unwrap_or_else(|_| SystemTime::now()));

    let drive_file = finish_file_entry(
        &creds,
        &stem,
        &file_type,
        size,
        &folder_uuid,
        &file_id,
        &creation,
        &modification,
        existing.as_ref(),
        overwrite,
    )
    .await?;

    try_upload_thumbnail(&creds, &drive_file.uuid, &file_type, path, size).await;

    emit_upload_success(&creds, &drive_file, existing.is_some());
    Ok(())
}

/// With `--overwrite`, the live file named `stem.file_type` already in
/// `folder_uuid`, if any (upstream `DriveFileService.findExistentFile`, via
/// `POST /folders/content/{uuid}/files/existence`). `None` without the flag.
async fn find_overwrite_target(
    creds: &internxt_core::models::Credentials,
    folder_uuid: &str,
    stem: &str,
    file_type: &str,
    overwrite: bool,
) -> Result<Option<DriveFileData>> {
    if !overwrite {
        return Ok(None);
    }
    let api = DriveApi::for_credentials(creds);
    let found = api
        .check_duplicate_files(&creds.token, folder_uuid, &[(stem, file_type)])
        .await?;
    Ok(found.into_iter().find(|f| {
        f.is_live()
            && f.plain_name.as_deref() == Some(stem)
            && f.file_type.as_deref().unwrap_or("") == file_type
    }))
}

/// Best-effort thumbnail: generate + upload a preview for thumbnailable images.
/// Failures are logged and swallowed — a thumbnail must never fail the upload
/// (mirrors upstream's `tryUploadThumbnail`).
async fn try_upload_thumbnail(
    creds: &internxt_core::models::Credentials,
    file_uuid: &str,
    file_type: &str,
    path: &Path,
    size: u64,
) {
    if !config::thumbnails_enabled() || !internxt_core::thumbnail::is_image_thumbnailable(file_type, size)
    {
        return;
    }
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
    let api = DriveApi::for_credentials(creds);
    match internxt_core::thumbnail::try_upload_thumbnail_from_path(
        &net,
        &api,
        &creds.token,
        creds.bucket(),
        creds.mnemonic(),
        file_uuid,
        file_type,
        path,
        size,
    )
    .await
    {
        Ok(_) => {}
        Err(e) => crate::output::status(&format!("Thumbnail skipped: {e}")),
    }
}

/// Upload a file whose body comes from stdin. Filename is required (stdin has none).
/// If `size_hint` is provided the body streams straight through (single-part, true
/// streaming); otherwise stdin is spooled to a temp file to learn its length first.
async fn upload_from_stdin(
    creds: &internxt_core::models::Credentials,
    name: Option<&str>,
    size_hint: Option<u64>,
    folder_uuid: &str,
    overwrite: bool,
    limit: crate::upload_limit::UploadLimit,
) -> Result<()> {
    let name = name.ok_or_else(|| anyhow!("--name <NAME> is required with --stdin"))?;
    let (stem, file_type) = derive_name_parts(Some(name), Path::new(name))?;
    let existing = find_overwrite_target(creds, folder_uuid, &stem, &file_type, overwrite).await?;

    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());

    let (file_id, size) = match size_hint {
        Some(sz) => {
            limit.check(sz)?;
            let id = if sz == 0 {
                String::new()
            } else {
                crate::output::status(&format!("Uploading {sz} bytes from stdin..."));
                let pb = crate::output::progress_bar(sz, "Uploading");
                // `.take(sz)` caps the reader at exactly the declared length, so an
                // oversized stdin input can't overrun the declared Content-Length —
                // it just leaves the excess sitting unread on stdin, which the
                // check right below catches.
                let id = upload_stream_to_network(
                    &net,
                    creds.bucket(),
                    creds.mnemonic(),
                    tokio::io::stdin().take(sz),
                    sz,
                    Some(crate::output::bar_sink(&pb)),
                )
                .await?;
                pb.finish_and_clear();
                id
            };
            reject_if_more_data(tokio::io::stdin(), sz).await?;
            (id, sz)
        }
        None => {
            crate::output::status("Buffering stdin...");
            let tmp = spool_stdin_to_temp().await?;
            limit.check(tmp.size)?;
            if tmp.size == 0 {
                (String::new(), 0)
            } else {
                crate::output::status(&format!("Uploading {} bytes from stdin...", tmp.size));
                let pb = crate::output::progress_bar(tmp.size, "Uploading");
                let size = tmp.size;
                let id = upload_stream_to_network(
                    &net,
                    creds.bucket(),
                    creds.mnemonic(),
                    tmp.file,
                    size,
                    Some(crate::output::bar_sink(&pb)),
                )
                .await?;
                pb.finish_and_clear();
                (id, size)
            }
            // spool handle dropped by now -> data gone (Unix: already unlinked)
        }
    };

    let now = to_rfc3339(SystemTime::now());
    let drive_file = finish_file_entry(
        creds,
        &stem,
        &file_type,
        size,
        folder_uuid,
        &file_id,
        &now,
        &now,
        existing.as_ref(),
        overwrite,
    )
    .await?;
    emit_upload_success(creds, &drive_file, existing.is_some());
    Ok(())
}

/// Create the drive file entry, or with `replace` point that existing entry at
/// the new content (`PUT /files/{uuid}`, upstream `replaceFile`; an empty replacement
/// is trashed and recreated, since an entry can't hold an empty fileId). Shared
/// by both upload paths; the caller handles any thumbnail and emits the
/// success line.
#[allow(clippy::too_many_arguments)]
async fn finish_file_entry(
    creds: &internxt_core::models::Credentials,
    stem: &str,
    file_type: &str,
    size: u64,
    folder_uuid: &str,
    file_id: &str,
    creation: &str,
    modification: &str,
    replace: Option<&DriveFileData>,
    overwrite_requested: bool,
) -> Result<internxt_core::models::DriveFileData> {
    let api = DriveApi::for_credentials(creds);
    if let Some(old) = replace {
        return api
            .replace_file_or_recreate(
                &creds.token,
                &old.uuid,
                file_id,
                size,
                stem,
                file_type,
                folder_uuid,
                creds.bucket(),
                creation,
                modification,
            )
            .await;
    }
    let drive_file = api
        .create_file_entry(
            &creds.token,
            stem,
            file_type,
            size,
            folder_uuid,
            file_id,
            creds.bucket(),
            creation,
            modification,
        )
        .await
        .map_err(|e| {
            let exists = e
                .chain()
                .filter_map(|c| c.downcast_ref::<internxt_core::ApiError>())
                .any(|a| a.status_code() == 409);
            let name = if file_type.is_empty() {
                stem.to_string()
            } else {
                format!("{stem}.{file_type}")
            };
            if exists && !overwrite_requested {
                e.context(format!(
                    "a file named {name} already exists there; pass --overwrite to replace it"
                ))
            } else if exists {
                // --overwrite found no live exact-name match (e.g. a name that
                // differs only in case), yet the API still reports a clash.
                e.context(format!(
                    "a file named like {name} already exists there but could not be matched \
                     for --overwrite (names must match exactly)"
                ))
            } else {
                e
            }
        })?;
    Ok(drive_file)
}

/// After streaming exactly `declared` bytes out of `probe_reader` (per a declared
/// `--size`), check whether it still has more data waiting. If so, `declared`
/// under-stated the actual input and the upload just completed would otherwise be
/// silently truncated with no indication anything was wrong. Reading a single probe
/// byte is enough to detect this without buffering the remainder of the stream.
async fn reject_if_more_data<R: tokio::io::AsyncRead + Unpin>(
    mut probe_reader: R,
    declared: u64,
) -> Result<()> {
    let mut probe = [0u8; 1];
    if probe_reader.read(&mut probe).await? > 0 {
        return Err(anyhow!(
            "--size {declared} is smaller than the actual input: more data remained after \
             {declared} bytes were read; refusing to upload a truncated file"
        ));
    }
    Ok(())
}

/// Emit the "File uploaded successfully" line (human + JSON).
fn emit_upload_success(
    creds: &internxt_core::models::Credentials,
    drive_file: &internxt_core::models::DriveFileData,
    overwritten: bool,
) {
    let ws_suffix = creds
        .workspace_id()
        .map(|id| format!("?workspaceid={id}"))
        .unwrap_or_default();
    // upstream says "overwritten" rather than "uploaded" when --overwrite replaced an
    // existing entry; `overwritten` in the JSON is the machine-readable half.
    let verb = if overwritten { "overwritten" } else { "uploaded" };
    crate::output::emit(
        &format!(
            "File {verb} successfully, view it at {}/file/{}{ws_suffix}",
            config::drive_web_url(),
            drive_file.uuid
        ),
        serde_json::json!({
            "success": true,
            "overwritten": overwritten,
            "file": { "uuid": drive_file.uuid },
        }),
    );
}

/// Spooled unknown-length stdin: an open handle (rewound to the start) plus its size.
/// The spool holds the plaintext about to be encrypted, so it is created owner-only
/// and never outlives the process: on Unix the name is unlinked right after the
/// open (only the fd keeps the data alive, so even Ctrl-C / SIGKILL leave nothing
/// behind); elsewhere a drop guard removes it on every normal or error exit.
struct TempSpool {
    file: tokio::fs::File,
    size: u64,
    #[cfg(not(unix))]
    _guard: SpoolPathGuard,
}

#[cfg(not(unix))]
struct SpoolPathGuard(PathBuf);

#[cfg(not(unix))]
impl Drop for SpoolPathGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Create a fresh owner-only (0600 on Unix) spool file under the temp dir. On Unix
/// its name is already unlinked when this returns.
fn create_spool_file() -> Result<(std::fs::File, PathBuf)> {
    let mut rnd = [0u8; 16];
    rand::rng().fill(&mut rnd);
    let path = std::env::temp_dir().join(format!("internxt-stdin-{}.tmp", hex::encode(rnd)));
    let mut opts = std::fs::OpenOptions::new();
    // create_new: never reuse (or follow a symlink planted at) an existing name.
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts
        .open(&path)
        .with_context(|| format!("creating stdin spool {}", path.display()))?;
    #[cfg(unix)]
    std::fs::remove_file(&path)
        .with_context(|| format!("unlinking stdin spool {}", path.display()))?;
    Ok((file, path))
}

/// Copy all of stdin into a private temp spool, returning a handle rewound to the
/// start + the size.
async fn spool_stdin_to_temp() -> Result<TempSpool> {
    use tokio::io::AsyncSeekExt;
    let (file, _path) = create_spool_file()?;
    #[cfg(not(unix))]
    let guard = SpoolPathGuard(_path);
    let mut file = tokio::fs::File::from_std(file);
    let mut stdin = tokio::io::stdin();
    let size = tokio::io::copy(&mut stdin, &mut file).await?;
    file.flush().await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    Ok(TempSpool {
        file,
        size,
        #[cfg(not(unix))]
        _guard: guard,
    })
}

/// Download + decrypt a file by uuid. Writes to a file under `directory` (default),
/// or to stdout when `to_stdout` is set (binary-clean: all chatter goes to stderr).
///
/// By default, writes go to a temp sibling file (`.{name}.inxt-{rand}.part`) that is
/// renamed into place only on full success, and removed on any error — mirroring
/// `sync::download_one` — so a failed download never leaves a truncated file at the
/// destination path. `legacy_write` restores the old behavior: writing directly to
/// the destination with no cleanup on error.
pub async fn download_file(
    id: Option<&str>,
    path: Option<&str>,
    directory: Option<&str>,
    overwrite: bool,
    to_stdout: bool,
    legacy_write: bool,
) -> Result<()> {
    if to_stdout && crate::output::is_json() {
        return Err(anyhow!("--stdout cannot be combined with --json"));
    }
    // When piping to stdout, status/progress must not pollute the data stream.
    let note = |m: &str| {
        if to_stdout {
            crate::output::status_err(m);
        } else {
            crate::output::status(m);
        }
    };

    let creds = auth::get_auth_details().await?;

    let api = DriveApi::for_credentials(&creds);
    let uuid = crate::paths::resolve_opt(
        &api,
        &creds.token,
        creds.root_folder(),
        id,
        path,
        crate::paths::Expect::File,
    )
    .await?
    .ok_or_else(|| anyhow!("Provide the file id (--id) or path (--path)"))?;
    let uuid = uuid.as_str();
    note("Getting file metadata...");
    let meta: DriveFileData = api.get_file_meta(&creds.token, uuid).await?;

    let name = meta
        .plain_name
        .clone()
        .or_else(|| meta.name.clone())
        .unwrap_or_else(|| uuid.to_string());
    let filename = match &meta.file_type {
        Some(t) if !t.is_empty() => format!("{name}.{t}"),
        _ => name.clone(),
    };

    // Resolve the output target. None == stdout.
    let out_path = if to_stdout {
        None
    } else {
        let dir = directory.filter(|d| !d.trim().is_empty()).unwrap_or(".");
        // The name is the server's — refuse one that would land outside `dir`.
        let p = crate::paths::join_local(Path::new(dir), crate::paths::local_component(&filename)?)?;
        if p.exists() && !overwrite {
            return Err(anyhow!(
                "File already exists, use --overwrite to overwrite: {}",
                p.display()
            ));
        }
        Some(p)
    };

    let size = meta.size.0;
    if size == 0 {
        if let Some(p) = &out_path {
            std::fs::write(p, b"")?;
            crate::output::emit(
                &format!("File downloaded successfully to {}", p.display()),
                serde_json::json!({ "success": true, "path": p.display().to_string() }),
            );
        } else {
            note("File downloaded (0 bytes).");
        }
        return Ok(());
    }

    let file_id = meta
        .file_id
        .clone()
        .ok_or_else(|| anyhow!("file has no network fileId"))?;
    let bucket = if meta.bucket.is_empty() {
        creds.bucket().to_string()
    } else {
        meta.bucket.clone()
    };

    note("Preparing network...");
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
    let links = net.get_download_links(&bucket, &file_id).await?;
    if matches!(links.version, None | Some(1)) {
        return Err(anyhow!("File version 1 not supported"));
    }

    let index = hex::decode(&links.index)?;
    let iv = &index[0..16];
    let key = crypto::generate_file_key(creds.mnemonic(), &bucket, &index)?;

    let mut shards = links.shards.clone();
    shards.sort_by_key(|s| s.index);

    // Safe (non-legacy) writes to a file land in a temp sibling first, renamed into
    // place only on success (mirrors `sync::download_one`); `--legacy-write` writes
    // straight to the destination, matching the old (and official CLI's) behavior.
    // The part file removes itself on error, drop, or Ctrl-C (see `part_file`).
    let mut part: Option<crate::part_file::PartFile> = None;
    let mut ctr = Ctr::new(&key, iv);
    let mut out: Box<dyn AsyncWrite + Unpin + Send> = match &out_path {
        Some(p) if !legacy_write => {
            crate::part_file::install_interrupt_cleanup();
            let (pf, f) = crate::part_file::PartFile::create(p)?;
            part = Some(pf);
            Box::new(f)
        }
        Some(p) => Box::new(tokio::fs::File::create(p).await?),
        None => Box::new(tokio::io::stdout()),
    };
    // Progress bar draws on stderr, so it never mixes into a piped download.
    let pb = crate::output::progress_bar(size, "Downloading");

    let result: Result<()> = async {
        for shard in &shards {
            let resp = net.download_shard_stream(&shard.url).await?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let mut bytes = chunk?.to_vec();
                ctr.apply(&mut bytes);
                out.write_all(&bytes).await?;
                pb.inc(bytes.len() as u64);
            }
        }
        out.flush().await?;
        Ok(())
    }
    .await;

    pb.finish_and_clear();
    // On error `part` drops here and takes the partial file with it.
    result?;
    drop(out);

    if let Some(pf) = part {
        // Safe to unwrap: `part` is only set when out_path is Some.
        pf.persist(out_path.as_ref().unwrap()).await?;
    }

    match &out_path {
        Some(p) => crate::output::emit(
            &format!("File downloaded successfully to {}", p.display()),
            serde_json::json!({ "success": true, "path": p.display().to_string() }),
        ),
        None => note("File downloaded to stdout."),
    }
    Ok(())
}

// ---- upload-folder ----

/// One scanned filesystem entry. `rel` is relative to the parent of the upload root,
/// so the upload root itself has `rel == <root basename>` (mirrors node's `relative`).
struct ScanNode {
    /// File stem (files) or directory basename (folders) — used as the Drive name.
    name: String,
    abs: PathBuf,
    rel: PathBuf,
    size: u64,
}

/// Node's `path.dirname` semantics: a single-component path → "root level" (None here),
/// otherwise the parent path. Used to map an item to its parent folder.
fn parent_key(rel: &Path) -> Option<PathBuf> {
    match rel.parent() {
        Some(p) if !p.as_os_str().is_empty() => Some(p.to_path_buf()),
        _ => None,
    }
}

/// Recursively scan a directory (pre-order: parent folder pushed before its children),
/// skipping symlinks. Empty (0-byte) files are included by default — Internxt's
/// free/legacy plans reject them server-side (HTTP 402), which now surfaces as a
/// normal per-file failure rather than silent loss — but `exclude_empty` (the
/// `--exclude-empty-files` flag) skips them client-side instead, for accounts
/// where that rejection is expected and not worth reporting. Returns total bytes.
fn scan_dir(
    current: &Path,
    parent: &Path,
    exclude_empty: bool,
    folders: &mut Vec<ScanNode>,
    files: &mut Vec<ScanNode>,
) -> u64 {
    let meta = match std::fs::symlink_metadata(current) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    let rel = current.strip_prefix(parent).unwrap_or(current).to_path_buf();

    if meta.is_file() {
        if exclude_empty && meta.len() == 0 {
            return 0;
        }
        // A partial download left by an interrupted ixr run is not user data.
        if current
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(crate::part_file::is_part_file_name)
        {
            return 0;
        }
        // Same split as `drive_file_type` — the two must agree for the
        // `--overwrite` pre-flight to find the entry the upload collides with.
        let name = current
            .file_name()
            .and_then(|s| s.to_str())
            .map(|n| crate::paths::split_file_name(n).0)
            .unwrap_or_else(|| "file".to_string());
        files.push(ScanNode {
            name,
            abs: current.to_path_buf(),
            rel,
            size: meta.len(),
        });
        return meta.len();
    }

    if meta.is_dir() {
        let name = current
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("folder")
            .to_string();
        folders.push(ScanNode {
            name,
            abs: current.to_path_buf(),
            rel,
            size: 0,
        });
        let mut total = 0;
        if let Ok(entries) = std::fs::read_dir(current) {
            for entry in entries.flatten() {
                total += scan_dir(&entry.path(), parent, exclude_empty, folders, files);
            }
        }
        return total;
    }
    0
}

/// `create_file_entry`, retrying transient failures. A gateway error can hide
/// a create that did go through, in which case the retry answers 409 "already
/// exists". That 409 only counts as success when the folder really holds an
/// entry for the network file just uploaded (same `fileId`) — the name may
/// just as well belong to a file that was there before (`upload folder`
/// merges into existing folders), which stays a failure.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_entry_retrying(
    api: &DriveApi,
    token: &str,
    plain: &str,
    file_type: &str,
    size: u64,
    parent_uuid: &str,
    file_id: &str,
    bucket: &str,
    creation: &str,
    modification: &str,
    mut on_retry: impl FnMut(usize, &anyhow::Error),
) -> Result<internxt_core::models::DriveFileData> {
    let retried = std::sync::atomic::AtomicBool::new(false);
    let res = crate::retry::retry_transient(
        || async {
            match api
                .create_file_entry(
                    token, plain, file_type, size, parent_uuid, file_id, bucket, creation, modification,
                )
                .await
            {
                Ok(d) => Ok(d),
                Err(e)
                    if retried.load(Ordering::SeqCst)
                        && !file_id.is_empty()
                        && internxt_core::api::api_status(&e) == Some(409) =>
                {
                    match find_entry_by_file_id(api, token, parent_uuid, file_id).await {
                        Some(d) => Ok(d),
                        None => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        },
        |n, e| {
            retried.store(true, Ordering::SeqCst);
            on_retry(n, e);
        },
    )
    .await?;
    Ok(res)
}

/// `replace_file` (`PUT /files/{uuid}`), retrying transient failures. The
/// request is not quite idempotent: the server answers 400 when the new
/// `fileId` already equals the entry's current one, which is exactly what a
/// retry sees if a gateway error hid a replace that did go through. After a
/// retry, that 400 counts as success only when the entry really points at
/// `file_id` now; otherwise it stays a failure. (The server checks this before
/// deleting the old network object, so a repeat never removes live content.)
pub(crate) async fn replace_entry_retrying(
    api: &DriveApi,
    token: &str,
    uuid: &str,
    file_id: &str,
    size: u64,
    mut on_retry: impl FnMut(usize, &anyhow::Error),
) -> Result<internxt_core::models::DriveFileData> {
    let retried = std::sync::atomic::AtomicBool::new(false);
    crate::retry::retry_transient(
        || async {
            match api.replace_file(token, uuid, file_id, size).await {
                Ok(d) => Ok(d),
                Err(e)
                    if retried.load(Ordering::SeqCst)
                        && internxt_core::api::api_status(&e) == Some(400) =>
                {
                    match api.get_file_meta(token, uuid).await {
                        Ok(d) if d.file_id.as_deref() == Some(file_id) => Ok(d),
                        _ => Err(e),
                    }
                }
                Err(e) => Err(e),
            }
        },
        |n, e| {
            retried.store(true, Ordering::SeqCst);
            on_retry(n, e);
        },
    )
    .await
}

/// The entry in `parent_uuid` whose network file is `file_id`, if any.
async fn find_entry_by_file_id(
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    file_id: &str,
) -> Option<internxt_core::models::DriveFileData> {
    let files = api.list_folder_subfiles(token, parent_uuid).await.ok()?;
    files
        .into_iter()
        .find(|f| f.get("fileId").and_then(|v| v.as_str()) == Some(file_id))
        .and_then(|f| serde_json::from_value(f).ok())
}

/// Network-upload + create-entry for a single scanned file. `replace_uuid` is
/// the entry the batched `--overwrite` pre-flight matched this file to, if any:
/// present, the bytes replace it in place instead of creating a new entry.
#[allow(clippy::too_many_arguments)]
async fn upload_one_file(
    net: &NetworkApi,
    api: &DriveApi,
    token: &str,
    bucket: &str,
    mnemonic: &str,
    file: &ScanNode,
    parent_uuid: &str,
    replace_uuid: Option<&str>,
    pb: &indicatif::ProgressBar,
    limit: crate::upload_limit::UploadLimit,
) -> Result<()> {
    let meta = std::fs::metadata(&file.abs)?;
    let size = meta.len();
    limit.check(size)?;
    let file_type = drive_file_type(&file.abs);

    let mut file_id = String::new();
    if size > 0 {
        let sink = crate::output::CountingSink::new(pb);
        file_id = crate::retry::retry_transient(
            || upload_file_to_network(net, bucket, mnemonic, &file.abs, size, Some(sink.attempt())),
            |n, e| {
                sink.rewind();
                pb.println(format!("Retrying upload of {} (attempt {}): {e:#}", file.name, n + 1));
            },
        )
        .await?;
    }

    let creation = to_rfc3339(meta.created().unwrap_or_else(|_| SystemTime::now()));
    let modification = to_rfc3339(meta.modified().unwrap_or_else(|_| SystemTime::now()));
    let drive_file = match replace_uuid {
        // Pointing the entry at the new bytes (`PUT /files/{uuid}`), retried
        // on transient failures like a create is.
        Some(uuid) if !file_id.is_empty() => {
            replace_entry_retrying(api, token, uuid, &file_id, size, |n, e| {
                pb.println(format!("Retrying {} (attempt {}): {e:#}", file.name, n + 1))
            })
            .await?
        }
        // An empty replacement trashes the old entry and creates a new one.
        // Not retried: a retry after a create that did land would answer 409
        // and leave the caller guessing which entry is live.
        Some(uuid) => {
            api.replace_file_or_recreate(
                token,
                uuid,
                &file_id,
                size,
                &file.name,
                &file_type,
                parent_uuid,
                bucket,
                &creation,
                &modification,
            )
            .await?
        }
        None => {
            create_entry_retrying(
                api,
                token,
                &file.name,
                &file_type,
                size,
                parent_uuid,
                &file_id,
                bucket,
                &creation,
                &modification,
                |n, e| pb.println(format!("Retrying {} (attempt {}): {e:#}", file.name, n + 1)),
            )
            .await?
        }
    };

    // Best-effort thumbnail; never fails the folder upload (silent — the shared
    // progress bar owns the terminal here).
    if config::thumbnails_enabled() && internxt_core::thumbnail::is_image_thumbnailable(&file_type, size)
    {
        let _ = internxt_core::thumbnail::try_upload_thumbnail_from_path(
            net, api, token, bucket, mnemonic, &drive_file.uuid, &file_type, &file.abs, size,
        )
        .await;
    }
    Ok(())
}

/// The directory `upload folder` actually walks, and the remote folder name it
/// gets: the canonical path, so a symlinked root is followed (symlinks *inside*
/// the tree are still skipped by [`scan_dir`]) and `.`, `..` or a trailing `/.`
/// name the real directory. A root with no final component (`/`) or a non-UTF-8
/// one has no usable name and is refused.
fn upload_root(local: &Path) -> Result<(PathBuf, String)> {
    let canon = std::fs::canonicalize(local)
        .with_context(|| format!("resolving {}", local.display()))?;
    let name = canon
        .file_name()
        .ok_or_else(|| {
            anyhow!(
                "cannot upload {}: it has no folder name to create on Drive",
                local.display()
            )
        })?
        .to_str()
        .ok_or_else(|| anyhow!("cannot upload {}: folder name is not valid UTF-8", canon.display()))?
        .to_string();
    Ok((canon, name))
}

/// Recursively upload a local folder tree to Internxt Drive. With `overwrite`,
/// files that already exist at their destination are replaced in place rather
/// than failing on the name clash — the collision lookup is batched, one request per
/// destination folder (see [`find_existing_files`]).
pub async fn upload_folder(
    local_path: &str,
    destination: Option<&str>,
    dest_path: Option<&str>,
    exclude_empty_files: bool,
    overwrite: bool,
    limit_args: &crate::upload_limit::UploadLimitArgs,
) -> Result<()> {
    let creds = Arc::new(auth::get_auth_details().await?);
    let limit = crate::upload_limit::resolve(limit_args, &creds).await?;

    let md = std::fs::metadata(local_path).map_err(|_| anyhow!("Not a directory: {local_path}"))?;
    if !md.is_dir() {
        return Err(anyhow!("Not a directory: {local_path}"));
    }
    let (root, root_name) = upload_root(Path::new(local_path))?;
    let root = root.as_path();
    let dest = {
        let api = DriveApi::for_credentials(&creds);
        crate::paths::resolve_destination_opt(
            &api,
            &creds.token,
            creds.root_folder(),
            destination,
            dest_path,
            crate::paths::Expect::Folder,
        )
        .await?
        .unwrap_or_else(|| creds.root_folder().to_string())
    };
    let bucket = creds.bucket().to_string();
    let mnemonic = creds.mnemonic().to_string();

    let parent = root.parent().unwrap_or_else(|| Path::new(""));
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let total_bytes = scan_dir(root, parent, exclude_empty_files, &mut folders, &mut files);

    let timer = Instant::now();
    crate::output::status("Preparing network...");
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
    let api = DriveApi::for_credentials(&creds);

    // Independent of `pb.println` (which indicatif silently drops when stderr
    // isn't a terminal — piped/scripted/CI runs): tracked here so a partial
    // failure — folder or file — is never invisible. Declared before the folder
    // loop so both loops share it: a folder-tree problem (a name collision our
    // own lookup couldn't resolve, a missing parent, an unretryable create error)
    // no longer aborts the whole upload — it skips just the affected subtree
    // (its files fall through to "Parent folder not found, skipping" below) and
    // is reported alongside file failures in the final summary/exit code.
    let failed: Arc<std::sync::Mutex<Vec<(String, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let total_folders = folders.len();

    // 1. Recreate the folder tree (sequential — children need their parent's uuid).
    let mut folder_map: HashMap<PathBuf, String> = HashMap::new();
    for f in &folders {
        let parent_uuid = match parent_key(&f.rel) {
            None => dest.clone(),
            Some(p) => match folder_map.get(&p) {
                Some(u) => u.clone(),
                None => {
                    let msg = "parent folder not found (its own creation failed earlier)";
                    crate::output::status(&format!("{}: {}, skipping...", f.rel.display(), msg));
                    failed.lock().unwrap().push((f.rel.display().to_string(), msg.to_string()));
                    continue;
                }
            },
        };
        // internxt-core 0.1.2+: on an "already exists" conflict, this looks up
        // and returns the *existing* folder's uuid instead of giving up, so a
        // name collision is transparently reused rather than treated as a
        // failure — `Ok(None)` is now reserved for the rarer case where even
        // that lookup couldn't find a match (e.g. a race where the folder was
        // renamed/deleted in between) or non-conflict retries were exhausted.
        match create_folder_with_retry(&api, &creds.token, &f.name, &parent_uuid).await {
            Ok(Some(uuid)) => {
                crate::output::status(&format!("Folder ready: {}", f.name));
                folder_map.insert(f.rel.clone(), uuid);
            }
            Ok(None) => {
                let msg = "could not create or find this folder at the destination";
                crate::output::status(&format!(
                    "Failed to resolve folder \"{}\" ({}): {}, skipping its contents...",
                    f.name,
                    f.rel.display(),
                    msg
                ));
                failed.lock().unwrap().push((f.rel.display().to_string(), msg.to_string()));
            }
            // Every later request would be refused the same way: stop now.
            Err(e) if crate::output::is_version_unsupported(&e) => return Err(e),
            Err(e) => {
                let reason = format!("{e:#}");
                crate::output::status(&format!(
                    "Failed to create folder \"{}\" ({}): {reason}, skipping its contents...",
                    f.name,
                    f.rel.display()
                ));
                failed.lock().unwrap().push((f.rel.display().to_string(), reason));
            }
        }
    }
    // Mitigates Internxt backend issue PB-1446 (folder not immediately consistent after creation).
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    // 2. Resolve every file's destination folder up front. This used to happen
    //    inline in the upload loop; it's hoisted because the --overwrite
    //    pre-flight has to know all the destinations before any transfer starts,
    //    so it can ask about a whole folder's worth of names in one request.
    let total_files = files.len();
    let mut ready: Vec<(ScanNode, String)> = Vec::with_capacity(total_files);
    // First version refusal from any file upload: stops scheduling more and is
    // returned instead of the per-file summary (upstream aborts the batch too).
    let refused: Arc<std::sync::Mutex<Option<anyhow::Error>>> = Arc::new(std::sync::Mutex::new(None));
    // Every spawned upload, so the first refusal can cancel the ones in flight
    // instead of letting each finish a network upload whose Drive entry would
    // be refused too.
    let in_flight: Arc<std::sync::Mutex<Vec<tokio::task::AbortHandle>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    for file in files {
        let parent_uuid = match parent_key(&file.rel) {
            None => dest.clone(),
            Some(p) => match folder_map.get(&p) {
                Some(u) => u.clone(),
                None => {
                    let msg = "parent folder not found (its creation failed earlier)";
                    crate::output::status(&format!("{}: {}, skipping...", file.rel.display(), msg));
                    failed.lock().unwrap().push((file.rel.display().to_string(), msg.to_string()));
                    continue;
                }
            },
        };
        ready.push((file, parent_uuid));
    }

    // 3. Collision pre-flight (--overwrite only): one batched existence request
    //    per destination folder, before any bytes move. A failure here aborts
    //    rather than falling back to plain creates, which would only fail with
    //    a 409 on every name the flag was asked to replace.
    let replace_map = if overwrite && !ready.is_empty() {
        let wanted: Vec<(String, String, String)> = ready
            .iter()
            .map(|(f, parent)| (parent.clone(), f.name.clone(), drive_file_type(&f.abs)))
            .collect();
        crate::output::status("Checking for existing files...");
        find_existing_files(&api, &creds.token, &wanted).await?
    } else {
        HashMap::new()
    };

    // 4. Upload files with bounded concurrency.
    let uploaded = Arc::new(AtomicU64::new(0));
    let overwritten = Arc::new(AtomicU64::new(0));
    let folder_map = Arc::new(folder_map);
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_FILE_UPLOADS));
    // One shared overall bar across all files (concurrent per-file bars would clash).
    let pb = crate::output::progress_bar(total_bytes, "Uploading");
    let mut handles = Vec::new();

    for (file, parent_uuid) in ready {
        let replace_uuid = replace_map
            .get(&(parent_uuid.clone(), file.name.clone(), drive_file_type(&file.abs)))
            .cloned();
        let replacing = replace_uuid.is_some();
        let permit = sem.clone().acquire_owned().await.unwrap();
        // A refusal may have landed while waiting for the permit.
        if refused.lock().unwrap().is_some() {
            break;
        }
        let net = net.clone();
        let api = DriveApi::for_credentials(&creds);
        let token = creds.token.clone();
        let bucket = bucket.clone();
        let mnemonic = mnemonic.clone();
        let uploaded = uploaded.clone();
        let overwritten = overwritten.clone();
        let pb = pb.clone();
        let failed = failed.clone();
        let refused_task = refused.clone();
        let in_flight_task = in_flight.clone();
        let handle = tokio::spawn(async move {
            let _permit = permit;
            match upload_one_file(
                &net,
                &api,
                &token,
                &bucket,
                &mnemonic,
                &file,
                &parent_uuid,
                replace_uuid.as_deref(),
                &pb,
                limit,
            )
            .await
            {
                Ok(()) => {
                    uploaded.fetch_add(file.size, Ordering::Relaxed);
                    if replacing {
                        overwritten.fetch_add(1, Ordering::Relaxed);
                        pb.println(format!("Overwrote {}", file.name));
                    } else {
                        pb.println(format!("Uploaded {}", file.name));
                    }
                }
                Err(e) if crate::output::is_version_unsupported(&e) => {
                    refused_task.lock().unwrap().get_or_insert(e);
                    for h in in_flight_task.lock().unwrap().iter() {
                        h.abort();
                    }
                }
                Err(e) => {
                    pb.println(format!("Failed to upload {}: {e}", file.name));
                    failed.lock().unwrap().push((file.rel.display().to_string(), format!("{e:#}")));
                }
            }
        });
        in_flight.lock().unwrap().push(handle.abort_handle());
        // Close the window between the check above and this push.
        if refused.lock().unwrap().is_some() {
            handle.abort();
        }
        handles.push(handle);
    }
    for h in handles {
        // An aborted upload (cancelled by a refusal) just ends here.
        let _ = h.await;
    }
    pb.finish_and_clear();
    if let Some(e) = refused.lock().unwrap().take() {
        return Err(e);
    }

    let root_folder_id = folder_map.get(Path::new(&root_name)).cloned().unwrap_or_default();
    let elapsed_ms = timer.elapsed().as_millis();
    let total_uploaded = uploaded.load(Ordering::Relaxed);
    let _ = total_bytes;

    let folder_url = format!("{}/folder/{}", config::drive_web_url(), root_folder_id);
    let failed = failed.lock().unwrap().clone();
    if !failed.is_empty() {
        let detail = failed
            .iter()
            .map(|(rel, err)| format!("{rel}: {err}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(anyhow!(
            "{} of {} folder(s)/file(s) failed ({} of {} bytes uploaded, folder: {folder_url}): {detail}",
            failed.len(),
            total_folders + total_files,
            total_uploaded,
            total_bytes,
        ));
    }
    // Never report success without the folder the upload went into.
    if root_folder_id.is_empty() {
        return Err(anyhow!("the remote folder {root_name:?} was not created"));
    }

    // Only mentioned in the human line when it actually happened, so the default
    // (no --overwrite) output is unchanged. The JSON field is always present.
    let total_overwritten = overwritten.load(Ordering::Relaxed);
    let overwrote = if total_overwritten > 0 {
        format!(", {total_overwritten} overwritten")
    } else {
        String::new()
    };
    crate::output::emit(
        &format!(
            "Folder uploaded in {elapsed_ms}ms, view it at {folder_url} \
             ({total_uploaded} bytes{overwrote})"
        ),
        serde_json::json!({
            "success": true,
            "folder": { "uuid": root_folder_id },
            "totalBytes": total_uploaded,
            "uploadTimeMs": elapsed_ms,
            "filesOverwritten": total_overwritten,
        }),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn stdin_spool_is_private_and_already_unlinked() {
        use std::io::{Seek, Write};
        use std::os::unix::fs::MetadataExt;
        let (mut f, path) = create_spool_file().unwrap();
        assert!(!path.exists(), "spool name must not outlive the open");
        assert_eq!(f.metadata().unwrap().mode() & 0o777, 0o600);
        // Still usable through the handle.
        f.write_all(b"abc").unwrap();
        f.rewind().unwrap();
        let mut s = String::new();
        std::io::Read::read_to_string(&mut f, &mut s).unwrap();
        assert_eq!(s, "abc");
    }

    #[cfg(unix)]
    #[test]
    fn upload_root_names_the_real_directory() {
        let base = std::env::temp_dir().join(format!("ixr-upload-root-{}", std::process::id()));
        let real = base.join("realname");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        std::os::unix::fs::symlink(&real, base.join("link")).unwrap();
        let canon = std::fs::canonicalize(&real).unwrap();
        for p in [
            real.clone(),
            base.join("link"),
            base.join("link/"),
            real.join("."),
            real.join("sub/.."),
        ] {
            let (root, name) = upload_root(&p).unwrap();
            assert_eq!(name, "realname", "{}", p.display());
            assert_eq!(root, canon, "{}", p.display());
        }
        assert!(upload_root(Path::new("/")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    // --- Bug A: under-declared `--size` on `--stdin` must error, not truncate ---

    #[tokio::test]
    async fn reject_if_more_data_errors_when_extra_data_remains() {
        // Simulates: `--size 3` declared, but the piped input had a 4th byte left
        // over after the first 3 were consumed by the (capped) upload stream.
        let leftover = std::io::Cursor::new(vec![b'x']);
        let err = reject_if_more_data(leftover, 3).await.unwrap_err();
        assert!(
            err.to_string().contains("smaller than the actual input"),
            "unexpected error message: {err}"
        );
    }

    #[tokio::test]
    async fn reject_if_more_data_ok_when_input_matches_declared_size() {
        // Simulates: `--size` matched reality exactly — stdin is at EOF right after
        // the declared number of bytes, so nothing should be flagged.
        let exhausted = std::io::Cursor::new(Vec::<u8>::new());
        reject_if_more_data(exhausted, 3).await.unwrap();
    }

    // --- Bug B: `--file` + `--stdin` together must error, not silently pick stdin ---

    #[tokio::test]
    async fn upload_file_rejects_file_and_stdin_together() {
        let limit_args = crate::upload_limit::UploadLimitArgs::default();
        let err = upload_file(
            Some("/some/file.txt"),
            None,
            None,
            true, // use_stdin
            Some("name.txt"),
            None,
            false, // overwrite
            &limit_args,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Provide either --file or --stdin, not both"),
            "unexpected error message: {err}"
        );
    }

    // --- Bug C: a Drive name containing `/` must error, not get silently
    // truncated to its last path component (at both call sites, via the shared
    // `derive_name_parts` helper / `paths::validate_name`). ---

    #[test]
    fn derive_name_parts_rejects_a_slash_in_an_explicit_name() {
        let err = derive_name_parts(Some("a/b"), Path::new("/tmp/fallback.txt")).unwrap_err();
        assert!(err.to_string().contains('/'), "unexpected error message: {err}");
    }

    #[test]
    fn derive_name_parts_accepts_a_plain_explicit_name() {
        let (stem, ext) = derive_name_parts(Some("report.pdf"), Path::new("/tmp/x")).unwrap();
        assert_eq!(stem, "report");
        assert_eq!(ext, "pdf");
    }

    #[test]
    fn derive_name_parts_falls_back_to_the_filesystem_path_when_no_name_given() {
        // `fallback_path` is a genuine filesystem path (e.g. --file's path), so
        // splitting it with file_stem/extension is fine even though it contains `/`.
        let (stem, ext) = derive_name_parts(None, Path::new("/tmp/dir/photo.png")).unwrap();
        assert_eq!(stem, "photo");
        assert_eq!(ext, "png");
    }

    #[tokio::test]
    async fn upload_from_stdin_name_arg_is_wired_through_derive_name_parts() {
        // `upload_from_stdin` builds its (stem, extension) via
        // `derive_name_parts(Some(name), Path::new(name))` — this is exactly that
        // call, confirming a slash in `--stdin`'s `--name` is rejected the same way
        // as `upload_file`'s `--name`, at the same call site the real function uses.
        let err = derive_name_parts(Some("a/b"), Path::new("a/b")).unwrap_err();
        assert!(err.to_string().contains('/'), "unexpected error message: {err}");
    }

    // --- `--overwrite` pre-flight: batching, grouping, and record matching ---

    fn triples(folder: &str, count: usize) -> Vec<(String, String, String)> {
        (0..count)
            .map(|i| (folder.to_string(), format!("file{i}"), "txt".to_string()))
            .collect()
    }

    #[test]
    fn plan_duplicate_checks_is_one_request_per_folder() {
        // The whole point of the batched pre-flight: a folder's worth of names
        // costs one existence request, not one per file.
        let plan = plan_duplicate_checks(&triples("folder-a", 12));
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].0, "folder-a");
        assert_eq!(plan[0].1.len(), 12);
        assert_eq!(plan[0].1[0], ("file0".to_string(), "txt".to_string()));
    }

    #[test]
    fn plan_duplicate_checks_splits_a_big_folder_into_capped_batches() {
        // Mirrors drive-web's 200-per-request cap on the same endpoint.
        let plan = plan_duplicate_checks(&triples("folder-a", 450));
        let sizes: Vec<usize> = plan.iter().map(|(_, batch)| batch.len()).collect();
        assert_eq!(sizes, vec![200, 200, 50]);
        assert!(plan.iter().all(|(folder, _)| folder == "folder-a"));
    }

    #[test]
    fn plan_duplicate_checks_groups_interleaved_folders_and_keeps_scan_order() {
        let files = vec![
            ("folder-a".to_string(), "one".to_string(), "txt".to_string()),
            ("folder-b".to_string(), "two".to_string(), "".to_string()),
            ("folder-a".to_string(), "three".to_string(), "md".to_string()),
        ];
        let plan = plan_duplicate_checks(&files);
        assert_eq!(plan.len(), 2, "one request per folder, not per file");
        assert_eq!(plan[0].0, "folder-a");
        assert_eq!(
            plan[0].1,
            vec![
                ("one".to_string(), "txt".to_string()),
                ("three".to_string(), "md".to_string()),
            ]
        );
        assert_eq!(plan[1].0, "folder-b");
        // An extensionless file is looked up under the empty type — the same
        // thing `create_file_entry` sends for it.
        assert_eq!(plan[1].1, vec![("two".to_string(), String::new())]);
    }

    #[test]
    fn plan_duplicate_checks_is_empty_for_no_files() {
        assert!(plan_duplicate_checks(&[]).is_empty());
    }

    #[test]
    fn drive_file_type_matches_what_the_upload_sends() {
        assert_eq!(drive_file_type(Path::new("/tmp/report.pdf")), "pdf");
        assert_eq!(drive_file_type(Path::new("/tmp/README")), "");
        assert_eq!(drive_file_type(Path::new("/tmp/archive.tar.gz")), "gz");
    }

    fn record(value: serde_json::Value) -> DriveFileData {
        serde_json::from_value(value).expect("valid DriveFileData")
    }

    #[test]
    fn existing_file_key_prefers_plain_name_and_defaults_the_type() {
        let r = record(serde_json::json!({
            "uuid": "u1", "plainName": "notes", "name": "encrypted-blob", "type": "txt"
        }));
        assert_eq!(existing_file_key(&r), Some(("notes".into(), "txt".into())));

        // No `type` at all -> the extensionless key, matching what we ask for.
        let r = record(serde_json::json!({ "uuid": "u2", "plainName": "LICENSE" }));
        assert_eq!(existing_file_key(&r), Some(("LICENSE".into(), String::new())));

        // Pre-plainName responses only carry `name`.
        let r = record(serde_json::json!({ "uuid": "u3", "name": "legacy", "type": "bin" }));
        assert_eq!(existing_file_key(&r), Some(("legacy".into(), "bin".into())));

        // Nameless record: skipped rather than keyed under something wrong.
        let r = record(serde_json::json!({ "uuid": "u4", "type": "txt" }));
        assert_eq!(existing_file_key(&r), None);
    }
}
