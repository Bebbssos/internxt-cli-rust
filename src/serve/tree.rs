//! Drive-tree navigation shared by the serve backends (WebDAV, FUSE, future
//! sftp/smb). Resolves a path (a list of name components) to a Drive item by
//! walking the folder tree from a root using the paginated `subfolders` /
//! `subfiles` listings — workspace-aware (those calls route through
//! `/workspaces/{id}/…`) and needing no local database.
//!
//! The WebDAV-specific URL parsing (`Resource`, trailing-slash semantics) lives
//! in `webdav::resource`; only the protocol-agnostic tree walk is here.

use anyhow::Result;
use serde_json::Value;

use super::cache::FolderCache;
use crate::paths;
use internxt_core::api::DriveApi;

/// A resolved Drive file.
#[derive(Clone, Debug)]
pub struct FileItem {
    pub uuid: String,
    pub plain_name: String,
    /// Extension without the dot (may be empty).
    pub file_type: String,
    pub size: u64,
    pub bucket: String,
    pub file_id: Option<String>,
    pub updated_at: String,
    /// When the *record* was created server-side (`createdAt`). Empty when the
    /// item was synthesized locally rather than parsed from a listing.
    pub created_at: String,
    /// The file's own creation time (`creationTime`, falling back to
    /// `createdAt`), as opposed to when the record was written.
    pub creation_time: String,
    /// The file's own modification time (`modificationTime`, falling back to
    /// `updatedAt`) — client-supplied and preserved across upload/replace.
    pub modification_time: String,
}

/// A resolved Drive folder.
#[derive(Clone, Debug, Default)]
pub struct FolderItem {
    pub uuid: String,
    pub plain_name: String,
    pub updated_at: String,
    /// See the matching fields on [`FileItem`]. Empty for the synthetic root
    /// and the virtual (`//`/`//backups`) groupings, which are never fetched
    /// as real folder records.
    pub created_at: String,
    pub creation_time: String,
    pub modification_time: String,
}

/// Either kind of Drive item.
#[derive(Clone, Debug)]
pub enum DriveItem {
    File(FileItem),
    Folder(FolderItem),
}

impl DriveItem {
    pub fn uuid(&self) -> &str {
        match self {
            DriveItem::File(f) => &f.uuid,
            DriveItem::Folder(f) => &f.uuid,
        }
    }
    pub fn is_folder(&self) -> bool {
        matches!(self, DriveItem::Folder(_))
    }
    /// The name a client sees: a folder's plainName, a file's display name.
    #[allow(dead_code)] // not every backend combination uses it
    pub fn name(&self) -> String {
        match self {
            DriveItem::File(f) => f.display_name(),
            DriveItem::Folder(f) => f.plain_name.clone(),
        }
    }
}

/// Run a move/rename that takes over the name of an item this process just
/// trashed (`name_freed`). Internxt applies the trash asynchronously, so the
/// name can stay taken for a moment and the call answer 409 — retried here
/// with a short backoff (~3.5 s in total). Without `name_freed` it runs once.
pub async fn retry_while_name_held<T, F, Fut>(name_freed: bool, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    const DELAYS_MS: [u64; 4] = [250, 500, 1000, 2000];
    let mut delays = DELAYS_MS.iter();
    loop {
        match op().await {
            Err(e) if name_freed && internxt_core::api::api_status(&e) == Some(409) => match delays.next() {
                Some(ms) => tokio::time::sleep(std::time::Duration::from_millis(*ms)).await,
                None => return Err(e),
            },
            other => return other,
        }
    }
}

/// A folder from a `create_folder` response, falling back to `name` when the
/// response (e.g. a workspace one) leaves `plainName` out.
pub fn created_folder(v: &Value, name: &str) -> FolderItem {
    let mut f = parse_folder(v);
    if f.plain_name.is_empty() {
        f.plain_name = name.to_string();
    }
    f
}

/// Split a display name into Drive's `plainName` + `type`, the same way every
/// serve backend's `split_name` does (a dotfile keeps its whole name). The
/// split itself is the CLI-wide [`crate::paths::split_file_name`].
pub fn split_display_name(name: &str) -> (String, String) {
    crate::paths::split_file_name(name)
}

impl FileItem {
    /// The entry a backend just wrote, built from what it wrote rather than
    /// from the create/replace response (whose size/fileId/updatedAt may be
    /// missing or predate the update). Only the uuid comes from the response.
    pub fn written(
        uuid: &str,
        plain: &str,
        ftype: &str,
        size: u64,
        file_id: &str,
        bucket: &str,
        updated_at: &str,
    ) -> Self {
        FileItem {
            uuid: uuid.to_string(),
            plain_name: plain.to_string(),
            file_type: ftype.to_string(),
            size,
            bucket: bucket.to_string(),
            file_id: (!file_id.is_empty()).then(|| file_id.to_string()),
            updated_at: updated_at.to_string(),
            // Unknown until the next listing; a caller holding the
            // create/replace response can fill them in (WebDAV does, so its
            // PUT `ETag` matches what PROPFIND later reports).
            created_at: String::new(),
            creation_time: String::new(),
            modification_time: String::new(),
        }
    }

    /// Display name = plainName + ".ext" when a type is present.
    pub fn display_name(&self) -> String {
        if self.file_type.is_empty() {
            self.plain_name.clone()
        } else {
            format!("{}.{}", self.plain_name, self.file_type)
        }
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// First non-empty string field among `keys` (the listings spell the same
/// timestamp differently across endpoints — camelCase in the folder-content
/// response, snake_case in the folder-meta one — and older records omit the
/// item-owned times entirely, hence the record-level fallback).
fn first_str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let s = str_field(v, k);
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

fn size_field(v: &Value) -> u64 {
    match v.get("size") {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

pub(crate) fn parse_folder(v: &Value) -> FolderItem {
    FolderItem {
        uuid: str_field(v, "uuid"),
        plain_name: str_field(v, "plainName"),
        updated_at: str_field(v, "updatedAt"),
        created_at: str_field(v, "createdAt"),
        creation_time: first_str_field(v, &["creationTime", "creation_time", "createdAt"]),
        modification_time: first_str_field(v, &["modificationTime", "modification_time", "updatedAt"]),
    }
}

pub(crate) fn parse_file(v: &Value) -> FileItem {
    FileItem {
        uuid: str_field(v, "uuid"),
        plain_name: str_field(v, "plainName"),
        file_type: str_field(v, "type"),
        size: size_field(v),
        bucket: str_field(v, "bucket"),
        file_id: {
            let id = str_field(v, "fileId");
            if id.is_empty() { None } else { Some(id) }
        },
        updated_at: str_field(v, "updatedAt"),
        created_at: str_field(v, "createdAt"),
        creation_time: first_str_field(v, &["creationTime", "creation_time", "createdAt"]),
        modification_time: first_str_field(v, &["modificationTime", "modification_time", "updatedAt"]),
    }
}

/// `true` for a `//`/`//backups` sentinel uuid (see `paths`) — a virtual
/// grouping has no files, and its subfolders come from
/// `virtual_folder_children`, not a real API call. Also used by every serve
/// backend to reject a mutation whose parent is virtual (read-only there).
pub(crate) fn is_virtual(uuid: &str) -> bool {
    paths::decode_virtual_root(uuid).is_some() || uuid == paths::VIRTUAL_BACKUPS_UUID
}

/// The synthetic children of a virtual `folder_uuid`, or `None` when it's a
/// real Drive folder (the common case — every lookup below falls through to
/// its normal real-API path then). Mirrors `fetch_folders`'s shape so
/// `list_folders`/`find_folder`/`find_folder_ci` can splice it in ahead of
/// their real lookup with one check.
async fn virtual_folder_children(api: &DriveApi, token: &str, folder_uuid: &str) -> Option<Result<Vec<FolderItem>>> {
    if let Some(real_root) = paths::decode_virtual_root(folder_uuid) {
        let mut out = vec![FolderItem {
            uuid: real_root.to_string(),
            plain_name: "drive".to_string(),
            ..Default::default()
        }];
        if !api.is_workspace() {
            out.push(FolderItem {
                uuid: paths::VIRTUAL_BACKUPS_UUID.to_string(),
                plain_name: "backups".to_string(),
                ..Default::default()
            });
        }
        return Some(Ok(out));
    }
    if folder_uuid == paths::VIRTUAL_BACKUPS_UUID {
        return Some(paths::fetch_backup_devices(api, token).await.map(|devices| {
            devices.iter().map(parse_folder).collect()
        }));
    }
    None
}

/// All EXISTS subfolders of a folder, following pagination, live (no cache
/// read or write).
async fn fetch_folders(api: &DriveApi, token: &str, folder_uuid: &str) -> Result<Vec<FolderItem>> {
    let items = api.list_folder_subfolders(token, folder_uuid).await?;
    Ok(items.iter().map(parse_folder).collect())
}

/// [`fetch_folders`] patched with this process's recent writes (see
/// `FolderCache::apply_folders`).
async fn fetch_folders_fresh(api: &DriveApi, token: &str, folder_uuid: &str, cache: &FolderCache) -> Result<Vec<FolderItem>> {
    let mut out = fetch_folders(api, token, folder_uuid).await?;
    cache.apply_folders(folder_uuid, &mut out);
    Ok(out)
}

/// [`list_files`] patched with this process's recent writes (see
/// `FolderCache::apply_files`).
async fn list_files_fresh(api: &DriveApi, token: &str, folder_uuid: &str, cache: &FolderCache) -> Result<Vec<FileItem>> {
    let mut out = list_files(api, token, folder_uuid).await?;
    cache.apply_files(folder_uuid, &mut out);
    Ok(out)
}

/// All EXISTS subfolders of a folder, following pagination. Served from `cache`
/// when a fresh entry exists; a miss populates it.
pub async fn list_folders(
    api: &DriveApi,
    token: &str,
    folder_uuid: &str,
    cache: &FolderCache,
) -> Result<Vec<FolderItem>> {
    if let Some(res) = virtual_folder_children(api, token, folder_uuid).await {
        return res;
    }
    if let Some(mut hit) = cache.get(folder_uuid) {
        cache.apply_folders(folder_uuid, &mut hit);
        return Ok(hit);
    }
    let ticket = cache.ticket();
    let out = fetch_folders_fresh(api, token, folder_uuid, cache).await?;
    cache.put(folder_uuid, out.clone(), ticket);
    Ok(out)
}

/// Find a subfolder of `parent_uuid` by name. Cache-backed like `list_folders`,
/// but a name miss against a *cached* listing doesn't get trusted blindly: the
/// entry may predate a folder created by another client (another device,
/// another `ixr` process, a plain `ixr` upload) since this process cached it,
/// which would otherwise make that folder — and everything under it — look
/// like it doesn't exist until the TTL expires. So a miss against a cache hit
/// forces one live re-fetch before concluding the name really isn't there.
pub async fn find_folder(
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    name: &str,
    cache: &FolderCache,
) -> Result<Option<FolderItem>> {
    if let Some(res) = virtual_folder_children(api, token, parent_uuid).await {
        return Ok(res?.into_iter().find(|f| f.plain_name == name));
    }
    if let Some(mut cached) = cache.get(parent_uuid) {
        cache.apply_folders(parent_uuid, &mut cached);
        if let Some(f) = cached.iter().find(|f| f.plain_name == name) {
            return Ok(Some(f.clone()));
        }
        let ticket = cache.ticket();
        let fresh = fetch_folders_fresh(api, token, parent_uuid, cache).await?;
        let found = fresh.iter().find(|f| f.plain_name == name).cloned();
        cache.put(parent_uuid, fresh, ticket);
        return Ok(found);
    }
    let ticket = cache.ticket();
    let out = fetch_folders_fresh(api, token, parent_uuid, cache).await?;
    let found = out.iter().find(|f| f.plain_name == name).cloned();
    cache.put(parent_uuid, out, ticket);
    Ok(found)
}

/// Case-insensitive sibling of [`find_folder`], for backends that advertise a
/// case-insensitive namespace to their client (WinFSP: `case_sensitive_search
/// = false`). Windows' own case-insensitive-volume name resolution can hand a
/// callback an upcased path for some request types (observed: the Rename
/// IRP's parent-directory components) even though the client typed — and
/// Explorer displays — the real case; a case-sensitive lookup against Drive's
/// exact-cased `plainName` then spuriously 404s. Same cache/re-fetch-on-miss
/// posture as `find_folder`.
#[cfg_attr(not(windows), allow(dead_code))] // used by the WinFSP backend only
pub async fn find_folder_ci(
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    name: &str,
    cache: &FolderCache,
) -> Result<Option<FolderItem>> {
    if let Some(res) = virtual_folder_children(api, token, parent_uuid).await {
        return Ok(res?.into_iter().find(|f| f.plain_name.eq_ignore_ascii_case(name)));
    }
    if let Some(mut cached) = cache.get(parent_uuid) {
        cache.apply_folders(parent_uuid, &mut cached);
        if let Some(f) = cached.iter().find(|f| f.plain_name.eq_ignore_ascii_case(name)) {
            return Ok(Some(f.clone()));
        }
        let ticket = cache.ticket();
        let fresh = fetch_folders_fresh(api, token, parent_uuid, cache).await?;
        let found = fresh.iter().find(|f| f.plain_name.eq_ignore_ascii_case(name)).cloned();
        cache.put(parent_uuid, fresh, ticket);
        return Ok(found);
    }
    let ticket = cache.ticket();
    let out = fetch_folders_fresh(api, token, parent_uuid, cache).await?;
    let found = out.iter().find(|f| f.plain_name.eq_ignore_ascii_case(name)).cloned();
    cache.put(parent_uuid, out, ticket);
    Ok(found)
}

/// Whether a folder has any child (subfolder or file) — what an rmdir must
/// refuse with "not empty". Always a live listing, never a cached one: a stale
/// cached "empty" would let the rmdir trash content added since. Patched with
/// this process's recent writes, so a child created a moment ago counts and
/// one trashed a moment ago doesn't, despite Internxt's listing lag. A virtual
/// folder always counts as non-empty.
pub async fn folder_has_children(api: &DriveApi, token: &str, folder_uuid: &str, cache: &FolderCache) -> Result<bool> {
    if is_virtual(folder_uuid) {
        return Ok(true);
    }
    let (folders, files) = tokio::try_join!(
        fetch_folders_fresh(api, token, folder_uuid, cache),
        list_files_fresh(api, token, folder_uuid, cache),
    )?;
    Ok(!folders.is_empty() || !files.is_empty())
}

/// All EXISTS subfiles of a folder, following pagination. Always empty for a
/// virtual (`//`/`//backups`) folder — those only ever have subfolders.
pub async fn list_files(api: &DriveApi, token: &str, folder_uuid: &str) -> Result<Vec<FileItem>> {
    if is_virtual(folder_uuid) {
        return Ok(Vec::new());
    }
    let items = api.list_folder_subfiles(token, folder_uuid).await?;
    Ok(items.iter().map(parse_file).collect())
}

/// All EXISTS subfiles of a folder, following pagination. Served from `cache`
/// when a fresh entry exists; a miss populates it.
///
/// Opt-in: callers that need read-your-own-writes visibility (a file this
/// process just uploaded must show up immediately) should invalidate the
/// parent's cache entry on their own mutations, same as folder callers already
/// do — see `Inner::finalize_write_inner`/`unlink`/`rename` in the FUSE
/// backend for the pattern.
pub async fn list_files_cached(
    api: &DriveApi,
    token: &str,
    folder_uuid: &str,
    cache: &FolderCache,
) -> Result<Vec<FileItem>> {
    if is_virtual(folder_uuid) {
        return Ok(Vec::new());
    }
    if let Some(mut hit) = cache.get_files(folder_uuid) {
        cache.apply_files(folder_uuid, &mut hit);
        return Ok(hit);
    }
    let ticket = cache.ticket();
    let out = list_files_fresh(api, token, folder_uuid, cache).await?;
    cache.put_files(folder_uuid, out.clone(), ticket);
    Ok(out)
}

/// Find a subfile of `parent_uuid` by display name (`plainName` + `.type`).
/// Cache-backed like `find_folder`: a name miss against a *cached* listing
/// forces one live re-fetch before concluding the file really isn't there, so
/// a file created by another device/process since this process cached the
/// listing doesn't look missing until the TTL expires.
pub async fn find_file(
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    name: &str,
    cache: &FolderCache,
) -> Result<Option<FileItem>> {
    if is_virtual(parent_uuid) {
        return Ok(None);
    }
    if let Some(mut cached) = cache.get_files(parent_uuid) {
        cache.apply_files(parent_uuid, &mut cached);
        if let Some(f) = cached.iter().find(|f| f.display_name() == name) {
            return Ok(Some(f.clone()));
        }
        let ticket = cache.ticket();
        let fresh = list_files_fresh(api, token, parent_uuid, cache).await?;
        let found = fresh.iter().find(|f| f.display_name() == name).cloned();
        cache.put_files(parent_uuid, fresh, ticket);
        return Ok(found);
    }
    let ticket = cache.ticket();
    let out = list_files_fresh(api, token, parent_uuid, cache).await?;
    let found = out.iter().find(|f| f.display_name() == name).cloned();
    cache.put_files(parent_uuid, out, ticket);
    Ok(found)
}

/// Case-insensitive sibling of [`find_file`] — see [`find_folder_ci`] for why
/// WinFSP needs this.
#[cfg_attr(not(windows), allow(dead_code))] // used by the WinFSP backend only
pub async fn find_file_ci(
    api: &DriveApi,
    token: &str,
    parent_uuid: &str,
    name: &str,
    cache: &FolderCache,
) -> Result<Option<FileItem>> {
    if is_virtual(parent_uuid) {
        return Ok(None);
    }
    if let Some(mut cached) = cache.get_files(parent_uuid) {
        cache.apply_files(parent_uuid, &mut cached);
        if let Some(f) = cached.iter().find(|f| f.display_name().eq_ignore_ascii_case(name)) {
            return Ok(Some(f.clone()));
        }
        let ticket = cache.ticket();
        let fresh = list_files_fresh(api, token, parent_uuid, cache).await?;
        let found = fresh.iter().find(|f| f.display_name().eq_ignore_ascii_case(name)).cloned();
        cache.put_files(parent_uuid, fresh, ticket);
        return Ok(found);
    }
    let ticket = cache.ticket();
    let out = list_files_fresh(api, token, parent_uuid, cache).await?;
    let found = out.iter().find(|f| f.display_name().eq_ignore_ascii_case(name)).cloned();
    cache.put_files(parent_uuid, out, ticket);
    Ok(found)
}

/// Resolve the folder at `components` (walking from `root`). `None` if any
/// segment is missing or is a file rather than a folder.
pub async fn resolve_folder(
    api: &DriveApi,
    token: &str,
    root: &str,
    root_updated_at: &str,
    components: &[String],
    cache: &FolderCache,
) -> Result<Option<FolderItem>> {
    let mut current = FolderItem {
        uuid: root.to_string(),
        updated_at: root_updated_at.to_string(),
        ..Default::default()
    };
    for comp in components {
        match find_folder(api, token, &current.uuid, comp, cache).await? {
            Some(f) => current = f,
            None => return Ok(None),
        }
    }
    Ok(Some(current))
}

/// Case-insensitive sibling of [`resolve_folder`] — see [`find_folder_ci`]
/// for why WinFSP needs this.
#[cfg_attr(not(windows), allow(dead_code))] // used by the WinFSP backend only
pub async fn resolve_folder_ci(
    api: &DriveApi,
    token: &str,
    root: &str,
    root_updated_at: &str,
    components: &[String],
    cache: &FolderCache,
) -> Result<Option<FolderItem>> {
    let mut current = FolderItem {
        uuid: root.to_string(),
        updated_at: root_updated_at.to_string(),
        ..Default::default()
    };
    for comp in components {
        match find_folder_ci(api, token, &current.uuid, comp, cache).await? {
            Some(f) => current = f,
            None => return Ok(None),
        }
    }
    Ok(Some(current))
}
