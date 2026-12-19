//! WebDAV method handlers. Each mirrors the corresponding upstream/cli handler's
//! observable behaviour (status codes, headers, XML body).
//!
//! Each handler takes a fresh credentials snapshot (`ctx.creds()`) at its start
//! so a background token refresh never changes the token mid-request.

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::TryStreamExt;
use rand::RngExt;
use serde_json::json;
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tokio_util::io::{ReaderStream, StreamReader};

use super::etag;
use super::precondition;
use super::resource::{self, DriveItem, FolderItem, Resource};
use super::xml;
use super::{log, now_rfc3339, status_response, AppError, Ctx};
use crate::serve::tree::{self, FileItem};
use internxt_core::api::DriveApi;

/// Split a filename into (stem, extension-without-dot).
fn split_name(name: &str) -> (String, String) {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name).to_string();
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("").to_string();
    // A leading-dot name like ".env" has no stem/ext split in the WebDAV sense.
    if stem.is_empty() {
        (name.to_string(), String::new())
    } else {
        (stem, ext)
    }
}

/// A UUID-v4-ish random identifier (hex with dashes). Used for lock tokens
/// (etags are content-derived — see `etag`).
fn random_uuid() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn content_type_for(name: &str) -> String {
    mime_guess::from_path(name)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string()
}

// ---- OPTIONS ----

pub fn options(req: Request) -> Result<Response, AppError> {
    let resource = Resource::parse(req.uri().path());
    let allow = if resource.url == "/" {
        "DELETE, GET, HEAD, LOCK, MKCOL, MOVE, OPTIONS, PROPFIND, PROPPATCH, PUT, UNLOCK"
    } else if resource.is_dir_hint {
        "DELETE, HEAD, LOCK, MKCOL, MOVE, OPTIONS, PROPFIND, PROPPATCH, UNLOCK"
    } else {
        "DELETE, GET, HEAD, LOCK, MOVE, OPTIONS, PROPFIND, PROPPATCH, PUT, UNLOCK"
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Allow", allow)
        .header("DAV", "1, 2, ordered-collections")
        .body(Body::empty())
        .unwrap())
}

// ---- body draining (keep-alive correctness) ----

/// Consume and discard a request body.
///
/// If a handler responds without reading the request body, hyper cannot resync
/// the connection when the client has pipelined the next request behind it, so
/// it closes the connection after the response. WinSCP reuses connections and
/// pipelines (PUT → PROPPATCH → PROPPATCH → PROPFIND), so an undrained PROPPATCH
/// body made the server FIN/RST the socket mid-flight → "connection aborted /
/// Could not send request body". Draining the small bodies of the methods we
/// don't otherwise consume keeps the connection alive.
pub async fn drain_body(body: Body) {
    let mut stream = body.into_data_stream();
    while let Ok(Some(_)) = stream.try_next().await {}
}

/// Drain the request body, then return a status-only error response. Used for
/// methods we don't implement (PROPPATCH / COPY / unknown verbs).
pub async fn unsupported(
    req: Request,
    status: StatusCode,
    message: impl Into<String>,
) -> Result<Response, AppError> {
    drain_body(req.into_body()).await;
    Ok(AppError::new(status, message.into()).into_response())
}

// ---- PROPFIND ----

pub async fn propfind(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let depth = req
        .headers()
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1")
        .to_string();
    let resource = Resource::parse(req.uri().path());
    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);

    let item = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?;
    let item = item.ok_or_else(|| AppError::not_found(""))?;

    let responses = match item {
        DriveItem::File(f) => xml::file_response(
            &resource.url,
            &f.display_name(),
            &content_type_for(&f.display_name()),
            &f.updated_at,
            f.size,
            &etag::file_etag(&f),
        ),
        DriveItem::Folder(folder) => {
            let mut out = xml::folder_response(
                &resource.url,
                &folder.plain_name,
                &folder.updated_at,
                &etag::folder_etag(&folder),
            );
            if depth != "0" {
                out.push_str(&folder_children(&api, token, &resource.url, &folder, &ctx.cache).await?);
            }
            out
        }
    };

    Ok(multistatus_response(&xml::multistatus(&responses)))
}

/// Build `<D:response>` nodes for a folder's immediate children.
async fn folder_children(
    api: &DriveApi,
    token: &str,
    base_url: &str,
    folder: &FolderItem,
    cache: &super::cache::FolderCache,
) -> Result<String> {
    // Ensure the base ends with '/' so child hrefs join cleanly.
    let base = if base_url.ends_with('/') {
        base_url.to_string()
    } else {
        format!("{base_url}/")
    };

    // Independent calls: run concurrently rather than paying two sequential
    // network round trips for one directory listing.
    let (folders, files) = tokio::try_join!(
        resource::list_folders(api, token, &folder.uuid, cache),
        resource::list_files_cached(api, token, &folder.uuid, cache),
    )?;

    let mut out = String::new();
    for f in folders {
        let href = format!("{base}{}/", f.plain_name);
        out.push_str(&xml::folder_response(
            &href,
            &f.plain_name,
            &f.updated_at,
            &etag::folder_etag(&f),
        ));
    }
    for f in files {
        let name = f.display_name();
        let href = format!("{base}{name}");
        out.push_str(&xml::file_response(
            &href,
            &name,
            &content_type_for(&name),
            &f.updated_at,
            f.size,
            &etag::file_etag(&f),
        ));
    }
    Ok(out)
}

// ---- GET / HEAD ----

pub async fn get(ctx: &Ctx, req: Request, head_only: bool) -> Result<Response, AppError> {
    let range_header = req
        .headers()
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let if_range = req
        .headers()
        .get("if-range")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());
    let resource = Resource::parse(req.uri().path());
    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);

    let item = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?;

    let file = match item {
        Some(DriveItem::File(f)) => f,
        // HEAD on a collection is allowed (200, no body); GET is not. Upstream
        // sets the ETag for either kind, so a collection HEAD carries one too.
        Some(DriveItem::Folder(folder)) if head_only => {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("ETag", etag::quoted(&etag::folder_etag(&folder)))
                .body(Body::empty())
                .unwrap());
        }
        Some(DriveItem::Folder(_)) => {
            return Err(AppError::not_found(format!(
                "{} is a collection, use PROPFIND instead.",
                resource.url
            )));
        }
        None => {
            return Err(AppError::not_found(format!(
                "Resource not found on Internxt Drive at {}",
                resource.url
            )));
        }
    };

    let size = file.size;
    let entity_tag = etag::quoted(&etag::file_etag(&file));
    // RFC 9110 §13.1.5: with `If-Range`, the range only applies while the
    // representation is unchanged. A stale validator (or a date, which we can't
    // compare reliably) means the client must get the whole new file, not a
    // slice of it spliced onto its old copy.
    let range_header = range_header.filter(|_| if_range.as_deref().is_none_or(|v| v == entity_tag));
    // Mirrors node: a Range header is only honored for a non-empty file; a
    // malformed or unsatisfiable range is a client error, not a silent
    // full-file fallback.
    let range = match range_header.as_deref() {
        Some(h) if size > 0 => Some(parse_range(h, size).map_err(|e| e.into_app_error(h, size))?),
        _ => None,
    };
    let content_length = range.map(|(_, len)| len).unwrap_or(size);

    // A honoured range is a 206 Partial Content naming the slice sent (upstream
    // GET/HEAD handlers, cli 1.6.9); a 200 with a partial body corrupts clients
    // that resume or seek.
    let mut builder = Response::builder()
        .status(if range.is_some() { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header("Content-Type", "application/octet-stream")
        .header("Content-Length", content_length.to_string())
        .header("Accept-Ranges", "bytes")
        .header("ETag", entity_tag);
    if let Some((start, len)) = range {
        builder = builder.header("Content-Range", format!("bytes {start}-{}/{size}", start + len - 1));
    }

    if head_only || size == 0 {
        return Ok(builder.body(Body::empty()).unwrap());
    }

    let file_id = file
        .file_id
        .ok_or_else(|| AppError::internal("file has no network fileId"))?;
    let bucket = if file.bucket.is_empty() {
        creds.bucket().to_string()
    } else {
        file.bucket.clone()
    };
    let mnemonic = creds.mnemonic().to_string();
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());

    // Producer task decrypts into one half of a duplex pipe; the other half is
    // streamed to the client as the response body. Bounded buffer => bounded RAM.
    let (mut writer, reader) = tokio::io::duplex(256 * 1024);
    tokio::spawn(async move {
        if let Err(e) =
            internxt_core::transfer::download_file_to_writer(&net, &mnemonic, &bucket, &file_id, &mut writer, range)
                .await
        {
            crate::serve::log::warn(&format!("[GET] download error: {e:#}"));
        }
        let _ = writer.shutdown().await;
    });

    Ok(builder
        .body(Body::from_stream(ReaderStream::new(reader)))
        .unwrap())
}

/// A `Range` header that couldn't be honored: syntactically invalid, or
/// syntactically fine but outside the file's bounds. Mirrors node's
/// `NetworkUtils.parseRangeHeader` (`range-parser` return codes -2/-1).
enum RangeError {
    Malformed,
    Unsatisfiable,
}

impl RangeError {
    fn into_app_error(self, header: &str, total: u64) -> AppError {
        let detail = format!("{{\"range\":\"{header}\",\"totalFileSize\":{total}}}");
        match self {
            RangeError::Malformed => {
                AppError::bad_request(format!("Malformed Range-Request. {detail}"))
            }
            RangeError::Unsatisfiable => AppError::new(
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("Unsatisfiable Range-Request. {detail}"),
            )
            .with_header("Content-Range", format!("bytes */{total}")),
        }
    }
}

/// Parse a `Range: bytes=…` header into `(start, len)` clamped to `total`.
/// Only a single range is supported; a comma-separated multi-range is treated
/// as malformed (multi-range responses aren't implemented, same as node).
fn parse_range(header: &str, total: u64) -> Result<(u64, u64), RangeError> {
    let spec = header.trim().strip_prefix("bytes=").ok_or(RangeError::Malformed)?;
    if spec.contains(',') {
        return Err(RangeError::Malformed);
    }
    let first = spec.trim();
    let (start_s, end_s) = first.split_once('-').ok_or(RangeError::Malformed)?;
    let (start, end) = if start_s.is_empty() {
        // Suffix range: last N bytes.
        let n: u64 = end_s.parse().map_err(|_| RangeError::Malformed)?;
        if n == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let n = n.min(total);
        (total - n, total - 1)
    } else {
        let start: u64 = start_s.parse().map_err(|_| RangeError::Malformed)?;
        let end: u64 = if end_s.is_empty() {
            total - 1
        } else {
            end_s.parse::<u64>().map_err(|_| RangeError::Malformed)?.min(total - 1)
        };
        (start, end)
    };
    if start > end || start >= total {
        return Err(RangeError::Unsatisfiable);
    }
    Ok((start, end - start + 1))
}

// ---- PUT ----

pub async fn put(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let resource = Resource::parse(req.uri().path());
    if resource.components.is_empty() {
        return Err(AppError::conflict("Cannot PUT to the root collection"));
    }
    let content_length = req
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    // Fail fast when the declared length already exceeds the cap: reject before
    // resolving folders or reading the body (an oversize upload aborts here).
    if let Some(sz) = content_length {
        if let Err(e) = ctx.upload_limit.check(sz) {
            return Err(AppError::payload_too_large(format!("{e}")));
        }
    }

    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);
    let parent_components = &resource.components[..resource.components.len() - 1];

    // Resolve (or create) the parent folder.
    let parent = match resource::resolve_folder(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        parent_components,
        &ctx.cache,
    )
    .await?
    {
        Some(p) => p,
        None => create_parents(ctx, &api, token, parent_components).await?,
    };
    if tree::is_virtual(&parent.uuid) {
        return Err(AppError::forbidden("Cannot write into a virtual (`//`/`//backups`) folder"));
    }

    // WebDAV PUT replaces an existing file; error on a same-named folder.
    let existing = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?;
    // For a same-named existing file, replace its content in place (PUT
    // /files/{uuid}) once the upload succeeds (except for a zero-byte body,
    // which the API refuses to replace in place), instead of trashing the old
    // entry up front — see the atomic-replace comment in fuse/fs.rs
    // (finalize_write) for why: delete-then-create leaves a window where a
    // failed upload or create_file_entry call loses the file permanently.
    if let Some(DriveItem::Folder(_)) = existing {
        return Err(AppError::conflict(
            "A folder exists on the cloud with the same name",
        ));
    }
    // `If-Match` / `If-None-Match: *` / `If-Unmodified-Since`: decided before
    // any of the body is read or uploaded. A small body is drained so the
    // connection survives the 412 (see `drain_body`).
    if let Err(e) = check_preconditions(req.headers(), existing.as_ref()) {
        if content_length.is_some_and(|n| n <= PRECONDITION_DRAIN_MAX) {
            drain_body(req.into_body()).await;
        }
        return Err(e);
    }
    let replace_uuid: Option<String> = match existing {
        Some(DriveItem::File(f)) => Some(f.uuid),
        _ => None,
    };
    let is_replacement = replace_uuid.is_some();

    let (plain, ftype) = split_name(&resource.name);
    let bucket = creds.bucket().to_string();
    let mnemonic = creds.mnemonic();
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());

    // Gate on the upload-concurrency limit (if any). Held across the whole
    // transfer so `--max-concurrent-uploads 1` serializes uploads: a burst of
    // parallel PUTs queues here instead of all hitting the storage backend at
    // once. Acquiring before the body is read means waiting requests don't yet
    // hold an open storage socket, so nothing idles out while queued.
    let _upload_permit = ctx.acquire_upload().await;

    // Upload the body to network storage. Two strategies:
    //
    // * Default (`--spool` off): stream the live client body straight through,
    //   learning the size from Content-Length. RAM-bounded, no temp disk, lowest
    //   latency — but the storage PUT socket is coupled to the client's pacing.
    // * `--spool` on: spool the request body to a temp file first, then upload
    //   from disk. Costs disk + a little latency, but (a) fully drains the client
    //   body up front so a storage-side failure can't leave an undrained body
    //   (that is what makes hyper abort the TCP connection — WinSCP "Could not
    //   send request body / connection aborted"), and (b) feeds the storage PUT
    //   from local disk continuously, avoiding the S3 "RequestTimeout: socket not
    //   read from or written to within the timeout period" that a stalled /
    //   executor-starved live stream can trip under a concurrent upload burst.
    // A thumbnailable image must be spooled to a temp file even in streaming mode:
    // thumbnail generation needs the bytes on disk after the main upload, and the
    // live streaming path retains nothing. `unwrap_or(1)` keeps unknown-length
    // images eligible (they spool anyway) while still honouring the size cap.
    let thumb_wanted = internxt_core::config::thumbnails_enabled()
        && internxt_core::thumbnail::is_image_thumbnailable(&ftype, content_length.unwrap_or(1));
    let spool_it = ctx.config.spool || content_length.is_none() || thumb_wanted;

    // `retained_tmp` keeps a spooled body alive past the upload so a thumbnail can
    // be built from it; dropped (temp deleted) at the end of the handler.
    let (file_id, size, retained_tmp) = if spool_it {
        let tmp = spool_body(req.into_body(), ctx.config.spool_dir.as_deref()).await?;
        ctx.upload_limit
            .check(tmp.size)
            .map_err(|e| AppError::payload_too_large(format!("{e}")))?;
        if tmp.size == 0 {
            (String::new(), 0, None)
        } else {
            let id = internxt_core::transfer::upload_file_to_network(
                &net, &bucket, mnemonic, &tmp.path, tmp.size, None,
            )
            .await?;
            let size = tmp.size;
            (id, size, Some(tmp))
        }
    } else {
        match content_length {
            Some(0) => (String::new(), 0, None),
            Some(sz) => {
                let stream = req
                    .into_body()
                    .into_data_stream()
                    .map_err(std::io::Error::other);
                let reader = StreamReader::new(stream);
                let id = internxt_core::transfer::upload_stream_to_network(&net, &bucket, mnemonic, reader, sz, None)
                    .await?;
                (id, sz, None)
            }
            // No declared length is handled by `spool_it` above (spooled).
            None => unreachable!("unknown-length bodies are spooled"),
        }
    };

    let now = now_rfc3339();
    let created = match &replace_uuid {
        Some(old_uuid) => {
            api.replace_file_or_recreate(
                token, old_uuid, &file_id, size, &plain, &ftype, &parent.uuid, &bucket, &now, &now,
            )
            .await?
        }
        None => {
            api.create_file_entry(
                token,
                &plain,
                &ftype,
                size,
                &parent.uuid,
                &file_id,
                &bucket,
                &now,
                &now,
            )
            .await?
        }
    };
    let result_uuid = created.uuid.clone();

    // The entry as it now exists: size/fileId from what was written (the
    // response's may predate the update), timestamps from the create/replace
    // response where it has them. The same item goes into the cache and feeds
    // the PUT `ETag` (mirrors upstream). For a create that is the tag a later
    // PROPFIND/GET computes too.
    let mut written = FileItem::written(&result_uuid, &plain, &ftype, size, &file_id, &bucket, &now);
    if let Some(t) = created.updated_at.filter(|t| !t.is_empty()) {
        written.updated_at = t;
    }
    written.created_at = created.created_at.unwrap_or_default();
    // Same fallbacks `tree::parse_file` applies to a listing (and upstream to
    // its ETag input), so the response's fields hash the way a listing's do.
    written.creation_time = created
        .creation_time
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| written.created_at.clone());
    written.modification_time = created
        .modification_time
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| written.updated_at.clone());
    // An in-place replace answers with the row as it was *before* the update,
    // so its times aren't the ones HEAD/PROPFIND will hash: read the row back.
    // If that can't confirm what was written, send no `ETag` rather than one
    // that never matches (a client would then fail every `If-Match`).
    let mut etag_known = true;
    if replace_uuid.as_deref() == Some(result_uuid.as_str()) {
        match api.get_file_meta_value(token, &result_uuid).await {
            Ok(v) => {
                let now_listed = tree::parse_file(&v);
                if now_listed.size == written.size && now_listed.file_id == written.file_id {
                    written.updated_at = now_listed.updated_at;
                    written.created_at = now_listed.created_at;
                    written.creation_time = now_listed.creation_time;
                    written.modification_time = now_listed.modification_time;
                } else {
                    etag_known = false;
                }
            }
            Err(e) => {
                crate::serve::log::warn(&format!("[PUT] reading back {} failed: {e:#}", resource.url));
                etag_known = false;
            }
        }
    }
    let put_etag = etag_known.then(|| etag::file_etag(&written));

    if let Some(tmp) = &retained_tmp {
        crate::serve::thumbnail::upload_thumbnail_best_effort(
            &net, &api, token, &bucket, mnemonic, &result_uuid, &ftype, &tmp.path, size, "webdav",
        )
        .await;
    }

    // New/replaced file must show up immediately for this process's own
    // subsequent PROPFIND/GET, same as a folder create already invalidates
    // (see `get_or_create_child`).
    // The listing lags the write, so record the new entry rather than rely on
    // a re-fetch (an emptied file is recreated under a new uuid).
    if let Some(old) = &replace_uuid
        && *old != result_uuid
    {
        ctx.cache.record_gone(old);
    }
    ctx.cache.record_file(&parent.uuid, written);

    let status = if is_replacement {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::CREATED
    };
    let mut builder = Response::builder().status(status);
    if let Some(tag) = &put_etag {
        builder = builder.header("ETag", etag::quoted(tag));
    }
    Ok(builder.body(Body::empty()).unwrap())
}

/// A temp file that deletes itself on drop. Used to spool an unknown-length PUT.
struct TempSpool {
    path: std::path::PathBuf,
    size: u64,
}
impl Drop for TempSpool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Copy a request body to a temp file. Used to decouple the upload from the
/// client (`--spool`) or to learn the length of a body sent without a
/// Content-Length. Streaming to disk keeps RAM bounded. `dir` overrides the
/// spool location (defaults to the system temp dir).
async fn spool_body(body: Body, dir: Option<&Path>) -> Result<TempSpool> {
    let mut rnd = [0u8; 16];
    rand::rng().fill(&mut rnd);
    let base = dir.map(|d| d.to_path_buf()).unwrap_or_else(std::env::temp_dir);
    let path = base.join(format!("internxt-webdav-{}.tmp", hex::encode(rnd)));
    let mut file = tokio::fs::File::create(&path).await?;
    let mut spool = TempSpool { path, size: 0 };
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let mut reader = StreamReader::new(stream);
    let size = tokio::io::copy(&mut reader, &mut file).await?;
    file.flush().await?;
    spool.size = size;
    Ok(spool)
}

// ---- MKCOL ----

pub async fn mkcol(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let resource = Resource::parse(req.uri().path());
    if resource.components.is_empty() {
        return Err(AppError::conflict("Root collection already exists"));
    }
    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);
    let parent_components = &resource.components[..resource.components.len() - 1];

    let parent = match resource::resolve_folder(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        parent_components,
        &ctx.cache,
    )
    .await?
    {
        Some(p) => p,
        None => create_parents(ctx, &api, token, parent_components).await?,
    };
    if tree::is_virtual(&parent.uuid) {
        return Err(AppError::forbidden("Cannot create a folder in a virtual (`//`/`//backups`) folder"));
    }

    // RFC 4918: MKCOL on an existing resource must fail with 405. Some clients
    // (e.g. QNAP HBS) abort the whole backup job on a 2xx here (matches upstream).
    let existing = resource::find_folder(&api, token, &parent.uuid, &resource.name, &ctx.cache)
        .await?
        .is_some();
    if existing {
        return Err(AppError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "Folder already exists",
        ));
    }

    // Conflict-tolerant create: a racing MKCOL/PUT may create it first; adopt
    // that instead of surfacing a 409/500 (which would abort the connection).
    get_or_create_child(ctx, &api, token, &parent.uuid, &resource.name).await?;

    let mut resp = multistatus_response(&xml::multistatus(""));
    *resp.status_mut() = StatusCode::CREATED;
    Ok(resp)
}

// ---- DELETE ----

pub async fn delete(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let resource = Resource::parse(req.uri().path());
    // The served root is the whole share (possibly the account root): never
    // trash it from a client request.
    if resource.components.is_empty() {
        return Err(AppError::forbidden("Cannot delete the root collection"));
    }
    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);
    refuse_virtual_parent(ctx, &api, token, &resource, "Cannot delete").await?;
    let item = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?
    .ok_or_else(|| {
        AppError::not_found(format!(
            "Resource not found on Internxt Drive at {}",
            resource.url
        ))
    })?;

    check_preconditions(req.headers(), Some(&item))?;

    delete_or_trash(ctx, &api, token, &item).await?;
    ctx.cache.record_gone(item.uuid());
    // The removed item's parent listing (folder or file) changed and its
    // uuid isn't known here, so clear the whole cache (deletes are far rarer
    // than reads).
    ctx.cache.clear();
    Ok(status_response(StatusCode::NO_CONTENT))
}

/// Trash or permanently delete a Drive item per the server's config.
async fn delete_or_trash(
    ctx: &Ctx,
    api: &DriveApi,
    token: &str,
    item: &DriveItem,
) -> Result<(), AppError> {
    let uuid = item.uuid();
    if tree::is_virtual(uuid) {
        return Err(AppError::forbidden("Cannot delete a virtual (`//`/`//backups`) folder"));
    }
    let type_str = if item.is_folder() { "folder" } else { "file" };
    if ctx.config.delete_permanently {
        if item.is_folder() {
            api.delete_folder(token, uuid).await?;
        } else {
            api.delete_file(token, uuid).await?;
        }
    } else {
        api.trash_items(token, json!([{ "uuid": uuid, "type": type_str }]))
            .await?;
    }
    Ok(())
}

// ---- MOVE ----

pub async fn mv(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let destination = req
        .headers()
        .get("destination")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| AppError::bad_request("Destination header not received"))?
        .to_string();
    // RFC 4918 §10.6: `Overwrite` defaults to T.
    let overwrite = req
        .headers()
        .get("overwrite")
        .and_then(|v| v.to_str().ok())
        .map(|v| !v.trim().eq_ignore_ascii_case("F"))
        .unwrap_or(true);

    let resource = Resource::parse(req.uri().path());
    let dest = Resource::parse(&strip_destination_host(&destination));
    let creds = ctx.creds();
    let token = &creds.token;
    let api = DriveApi::for_credentials(&creds);

    // Reject impossible targets before touching anything: the root, the source
    // itself, an ancestor of the source (replacing it would delete the source
    // with it), or a path inside the source (a folder can't contain itself).
    let is_prefix = |a: &[String], b: &[String]| a.len() <= b.len() && b[..a.len()] == *a;
    if dest.components.is_empty() || resource.components.is_empty() {
        return Err(AppError::forbidden("Cannot move to or from the root collection"));
    }
    if is_prefix(&dest.components, &resource.components)
        || is_prefix(&resource.components, &dest.components)
    {
        return Err(AppError::forbidden(format!(
            "Cannot move '{}' onto itself, an ancestor or a path inside it",
            resource.url
        )));
    }

    let item = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?
    .ok_or_else(|| {
        AppError::not_found(format!(
            "Resource not found on Internxt Drive at {}",
            resource.url
        ))
    })?;
    if tree::is_virtual(item.uuid()) {
        return Err(AppError::forbidden("Cannot move/rename a virtual (`//`/`//backups`) folder"));
    }
    refuse_virtual_parent(ctx, &api, token, &resource, "Cannot move/rename").await?;
    // Conditional headers apply to the request URL, i.e. the source.
    check_preconditions(req.headers(), Some(&item))?;

    // Resolve (or create) the destination parent and check it before any
    // destination is replaced, so a refused or failing move loses nothing.
    let dest_parent_components = &dest.components[..dest.components.len() - 1];
    let dest_parent = match resource::resolve_folder(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        dest_parent_components,
        &ctx.cache,
    )
    .await?
    {
        Some(p) => p,
        None => create_parents(ctx, &api, token, dest_parent_components).await?,
    };
    if tree::is_virtual(&dest_parent.uuid) {
        return Err(AppError::forbidden("Cannot move into a virtual (`//`/`//backups`) folder"));
    }

    // A destination already mapped to another resource: 412 with Overwrite: F;
    // otherwise it is replaced and the answer is 204 instead of 201 (upstream MOVE
    // handler, cli 1.6.9). It is moved to the trash first (never hard-deleted
    // yet), so a failing move can put it back.
    let existing_dest = resource::resolve_item(
        &api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &dest,
        &ctx.cache,
    )
    .await?
    .filter(|d| d.uuid() != item.uuid());
    if let Some(d) = &existing_dest {
        if !overwrite {
            return Err(AppError::new(
                StatusCode::PRECONDITION_FAILED,
                format!("Destination '{}' already exists", dest.url),
            ));
        }
        if tree::is_virtual(d.uuid()) {
            return Err(AppError::forbidden("Cannot replace a virtual (`//`/`//backups`) folder"));
        }
        log(&format!("[MOVE] Destination '{}' already exists, overwriting it", dest.url));
        let kind = if d.is_folder() { "folder" } else { "file" };
        api.trash_items(token, json!([{ "uuid": d.uuid(), "type": kind }]))
            .await?;
    }

    let moved = move_and_rename(&api, token, &item, &resource, &dest, &dest_parent.uuid, &ctx.cache, existing_dest.is_some()).await;
    ctx.cache.clear();
    if moved.is_ok() {
        if let Some(d) = &existing_dest {
            ctx.cache.record_gone(d.uuid());
        }
        match &item {
            DriveItem::Folder(f) => ctx.cache.record_folder(
                &dest_parent.uuid,
                FolderItem { plain_name: dest.name.clone(), ..f.clone() },
            ),
            DriveItem::File(f) => {
                let (plain, ftype) = split_name(&dest.name);
                ctx.cache.record_file(
                    &dest_parent.uuid,
                    FileItem { plain_name: plain, file_type: ftype, ..f.clone() },
                );
            }
        }
    }

    match (moved, existing_dest) {
        (Ok(()), Some(d)) => {
            if ctx.config.delete_permanently {
                // The replaced item is in the trash; honour --delete-permanently
                // now that the move went through. Best-effort: it is already gone
                // from the client's view either way.
                let res = if d.is_folder() {
                    api.delete_folder(token, d.uuid()).await
                } else {
                    api.delete_file(token, d.uuid()).await
                };
                if let Err(e) = res {
                    crate::serve::log::warn(&format!(
                        "[MOVE] replaced '{}' left in the trash, permanent delete failed: {e:#}",
                        dest.url
                    ));
                }
            }
            Ok(status_response(StatusCode::NO_CONTENT))
        }
        (Ok(()), None) => Ok(status_response(StatusCode::CREATED)),
        (Err(e), Some(d)) => {
            // Put the replaced destination back where it was.
            let restored = if d.is_folder() {
                api.move_folder(token, d.uuid(), &dest_parent.uuid).await.map(|_| ())
            } else {
                api.move_file(token, d.uuid(), &dest_parent.uuid).await.map(|_| ())
            };
            if let Err(r) = restored {
                crate::serve::log::warn(&format!(
                    "[MOVE] move failed and restoring the replaced '{}' from the trash also \
                     failed: {r:#}",
                    dest.url
                ));
            }
            Err(e.into())
        }
        (Err(e), None) => Err(e.into()),
    }
}

/// Move `item` (at `resource`) to `dest` under `dest_parent_uuid`: a rename
/// within the same folder, otherwise a move plus a rename when the name changes.
#[allow(clippy::too_many_arguments)]
async fn move_and_rename(
    api: &DriveApi,
    token: &str,
    item: &DriveItem,
    resource: &Resource,
    dest: &Resource,
    dest_parent_uuid: &str,
    cache: &crate::serve::cache::FolderCache,
    name_freed: bool,
) -> Result<()> {
    if resource.parent_path == dest.parent_path {
        return rename_to(api, token, item, &dest.name, name_freed).await;
    }
    let current_name = match item {
        DriveItem::Folder(f) => f.plain_name.clone(),
        DriveItem::File(f) => f.display_name(),
    };
    // Only a move that keeps the name can collide with the just-trashed target.
    let move_frees = name_freed && current_name == dest.name;
    match item {
        DriveItem::Folder(f) => {
            tree::retry_while_name_held(move_frees, || api.move_folder(token, &f.uuid, dest_parent_uuid))
                .await?;
        }
        DriveItem::File(f) => {
            tree::retry_while_name_held(move_frees, || api.move_file(token, &f.uuid, dest_parent_uuid))
                .await?;
        }
    }
    // Recorded now, so a failing rename below can't leave an older record
    // showing the item in its old folder.
    cache.record_renamed(dest_parent_uuid, item, &current_name);
    if current_name != dest.name {
        rename_to(api, token, item, &dest.name, name_freed).await?;
    }
    Ok(())
}

/// Rename a Drive item to `new_name` (file names split into plainName + type).
async fn rename_to(
    api: &DriveApi,
    token: &str,
    item: &DriveItem,
    new_name: &str,
    name_freed: bool,
) -> Result<()> {
    match item {
        DriveItem::Folder(f) => {
            tree::retry_while_name_held(name_freed, || api.rename_folder(token, &f.uuid, new_name)).await?;
        }
        DriveItem::File(f) => {
            let (plain, ftype) = split_name(new_name);
            tree::retry_while_name_held(name_freed, || api.rename_file(token, &f.uuid, &plain, &ftype))
                .await?;
        }
    }
    Ok(())
}

/// Strip the scheme + authority from a Destination header, returning the path.
fn strip_destination_host(dest: &str) -> String {
    let lower = dest.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        // Skip past "scheme://authority" to the first '/' of the path.
        if let Some(rest) = dest.splitn(4, '/').nth(3) {
            return format!("/{rest}");
        }
        return "/".to_string();
    }
    dest.to_string()
}

// ---- PROPPATCH ----

/// Refuse every property change with a 207 Multi-Status (see `proppatch`).
/// 404 when the resource doesn't exist, as upstream.
pub async fn proppatch(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let resource = Resource::parse(req.uri().path());
    // Bodies are tiny XML documents; cap what we buffer anyway.
    let bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
        .await
        .map_err(|e| AppError::bad_request(format!("Unreadable PROPPATCH body: {e}")))?;
    let creds = ctx.creds();
    let api = DriveApi::for_credentials(&creds);
    let item = resource::resolve_item(
        &api,
        &creds.token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await?;
    if item.is_none() {
        return Err(AppError::not_found(format!(
            "Resource not found on Internxt Drive at {}",
            resource.url
        )));
    }
    let props = super::proppatch::requested_properties(&String::from_utf8_lossy(&bytes));
    Ok(multistatus_response(&super::proppatch::forbidden_multistatus(&resource.url, &props)))
}

// ---- LOCK / UNLOCK ----

pub async fn lock(ctx: &Ctx, req: Request) -> Result<Response, AppError> {
    let token = format!("opaquelocktoken:{}", random_uuid());
    let (parts, body) = req.into_parts();
    let depth = parts
        .headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0")
        .to_string();
    let timeout = parts
        .headers
        .get("timeout")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("Second-300")
        .to_string();
    let path = parts.uri.path().to_string();
    // LOCK carries a request body (the lock-info XML); drain it so hyper keeps
    // the connection alive for the client's next (pipelined) request.
    drain_body(body).await;

    // RFC 4918 §9.10.1: locking an unmapped URL creates a lock-null resource and
    // is answered 201 Created; locking an existing resource is 200 (upstream, cli 1.6.9).
    let resource = Resource::parse(&path);
    let creds = ctx.creds();
    let api = DriveApi::for_credentials(&creds);
    // The status is advisory: if the lookup fails, still grant the lock (as
    // before this lookup existed) rather than failing the client's LOCK.
    let exists = match resource::resolve_item(
        &api,
        &creds.token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        &resource,
        &ctx.cache,
    )
    .await
    {
        Ok(item) => item.is_some(),
        Err(e) => {
            crate::serve::log::warn(&format!("[LOCK] lookup of {path} failed, granting anyway: {e:#}"));
            true
        }
    };

    log(&format!("[LOCK] Granted lock token {token} for {path}"));
    let body = xml::lock_discovery(&token, &path, &depth, &timeout);
    Ok(Response::builder()
        .status(if exists { StatusCode::OK } else { StatusCode::CREATED })
        .header("Lock-Token", format!("<{token}>"))
        .header("Content-Type", "application/xml; charset=\"utf-8\"")
        .body(Body::from(body))
        .unwrap())
}

// ---- shared helpers ----

/// Largest declared body a refused PUT still drains to keep the connection.
const PRECONDITION_DRAIN_MAX: u64 = 1024 * 1024;

/// 412 unless the request's conditional headers hold for `item` (the target as
/// it is now; `None` = nothing there). See `precondition`.
fn check_preconditions(headers: &axum::http::HeaderMap, item: Option<&DriveItem>) -> Result<(), AppError> {
    let current = item.map(|i| match i {
        DriveItem::File(f) => precondition::Validators { etag: etag::file_etag(f), updated_at: f.updated_at.clone() },
        DriveItem::Folder(f) => precondition::Validators { etag: etag::folder_etag(f), updated_at: f.updated_at.clone() },
    });
    if precondition::passes(headers, current.as_ref()) {
        Ok(())
    } else {
        Err(AppError::new(StatusCode::PRECONDITION_FAILED, "Precondition failed"))
    }
}

/// 403 when `resource`'s parent is a virtual (`//`/`//backups`) folder: its
/// children are the account/workspace root and the backup devices, which every
/// serve backend treats as read-only (same rule as PUT/MKCOL/MOVE's
/// destination). A missing parent passes — the caller's own lookup 404s.
async fn refuse_virtual_parent(
    ctx: &Ctx,
    api: &DriveApi,
    token: &str,
    resource: &Resource,
    action: &str,
) -> Result<(), AppError> {
    let parent_components = &resource.components[..resource.components.len().saturating_sub(1)];
    let parent = resource::resolve_folder(
        api,
        token,
        &ctx.root_folder,
        &ctx.root_updated_at,
        parent_components,
        &ctx.cache,
    )
    .await?;
    if parent.is_some_and(|p| tree::is_virtual(&p.uuid)) {
        return Err(AppError::forbidden(format!(
            "{action} '{}': it is inside a virtual (`//`/`//backups`) folder",
            resource.url
        )));
    }
    Ok(())
}

/// Create every folder in `components` under the root, honoring `create_full_path`.
async fn create_parents(
    ctx: &Ctx,
    api: &DriveApi,
    token: &str,
    components: &[String],
) -> Result<FolderItem, AppError> {
    if !ctx.config.create_full_path {
        return Err(AppError::conflict(
            "Parent folders not found on Internxt Drive (createFullPath is disabled)",
        ));
    }
    let mut current = FolderItem {
        uuid: ctx.root_folder.clone(),
        updated_at: ctx.root_updated_at.clone(),
        ..Default::default()
    };
    for comp in components {
        current = get_or_create_child(ctx, api, token, &current.uuid, comp).await?;
    }
    Ok(current)
}

/// Number of attempts when creating a folder that may be racing another request.
const FOLDER_CREATE_ATTEMPTS: usize = 6;

/// Find the child folder `name` under `parent_uuid`, creating it if missing.
///
/// Concurrent uploads into a not-yet-existing folder (e.g. WinSCP fanning out a
/// batch with `--create-full-path`) all try to create the same folder at once;
/// the backend then answers one with success and the rest with 409/500. Left
/// unhandled those become early PUT errors that drop the (large-bodied) TCP
/// connection, which WinSCP reports as "connection aborted". So on any create
/// failure we re-list (the winner's folder is now there) and adopt it, retrying
/// a few times for transient backend errors.
async fn get_or_create_child(
    ctx: &Ctx,
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    name: &str,
) -> Result<FolderItem, AppError> {
    // A virtual folder lists only its synthetic children; never send its
    // sentinel uuid to the API as a parent (e.g. a `--create-full-path` PUT to
    // `/backups/<new>/f`).
    if tree::is_virtual(parent_uuid) {
        if let Some(f) = resource::find_folder(api, token, parent_uuid, name, &ctx.cache).await? {
            return Ok(f);
        }
        return Err(AppError::forbidden("Cannot create a folder in a virtual (`//`/`//backups`) folder"));
    }
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..FOLDER_CREATE_ATTEMPTS {
        // `find_folder` already bypasses a stale cache hit on a name miss, so a
        // concurrently-created folder is seen without needing to invalidate here.
        if let Some(f) = resource::find_folder(api, token, parent_uuid, name, &ctx.cache).await? {
            return Ok(f);
        }

        match api.create_folder(token, name, parent_uuid).await {
            Ok(v) => {
                // Take the timestamps from the create response so the new
                // folder's ETag already matches what a later listing yields.
                let mut folder = tree::parse_folder(&v);
                if folder.uuid.is_empty() {
                    return Err(anyhow!("created folder has no uuid").into());
                }
                folder.plain_name = name.to_string();
                if folder.updated_at.is_empty() {
                    folder.updated_at = now_rfc3339();
                }
                ctx.cache.record_folder(parent_uuid, folder.clone());
                return Ok(folder);
            }
            // Lost the race (already exists) or a transient backend error: loop
            // back, re-list, and adopt the folder the winner created.
            Err(e) => {
                last_err = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(
                    120 * (attempt as u64 + 1),
                ))
                .await;
            }
        }
    }
    // Exhausted attempts without seeing the folder appear.
    Err(last_err
        .map(AppError::from)
        .unwrap_or_else(|| AppError::internal("failed to create folder")))
}

/// A 207 Multi-Status response with an XML body.
fn multistatus_response(body: &str) -> Response {
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header("Content-Type", "application/xml; charset=\"utf-8\"")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        assert!(matches!(parse_range("bytes=0-9", 100), Ok((0, 10))));
        assert!(matches!(parse_range("bytes=-10", 100), Ok((90, 10))));
        assert!(matches!(parse_range("bytes=95-", 100), Ok((95, 5))));
        assert!(matches!(parse_range("bytes=200-", 100), Err(RangeError::Unsatisfiable)));
        assert!(matches!(parse_range("items=0-1", 100), Err(RangeError::Malformed)));
        assert!(matches!(parse_range("bytes=0-1,4-5", 100), Err(RangeError::Malformed)));
    }

    #[test]
    fn unsatisfiable_range_names_the_size() {
        let e = RangeError::Unsatisfiable.into_app_error("bytes=200-", 100);
        assert_eq!(e.status.as_u16(), 416);
        assert!(e.headers.iter().any(|(n, v)| *n == "Content-Range" && v == "bytes */100"));
    }
}
