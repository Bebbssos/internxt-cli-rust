//! One-way folder sync: `sync-up` (local → remote) and `sync-down` (remote → local).
//!
//! One-shot reconcile pass, not a daemon. The source side always wins — no
//! bidirectional mode, no conflict policy, no sync-state DB. Change detection
//! compares `size`, then `modificationTime` (±2s FS-granularity tolerance).
//! Tree walk is keyed by POSIX relative path, case-sensitive. Workspace-aware for
//! free via `DriveApi::for_credentials` + the `creds.*()` helpers.

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

use internxt_core::api::DriveApi;
use crate::auth;
use internxt_core::transfer::{create_folder_with_retry, upload_file_to_network};
use internxt_core::crypto::{self, Ctr};
use internxt_core::models::Credentials;
use internxt_core::network::NetworkApi;
use crate::output;

/// Files whose mtimes differ by more than this many seconds are "changed"
/// (absorbs FS timestamp granularity between local and remote). Also reused by
/// `compare` for its `--check-modified` tolerance.
pub(crate) const MTIME_TOL_SECS: i64 = 2;
const MAX_CONCURRENT_TRANSFERS: usize = 10;

/// What to do with items that exist only on the destination side.
#[derive(Clone, Copy, PartialEq)]
enum DeleteMode {
    /// Leave destination-only items untouched.
    None,
    /// sync-up: move remote extras to trash. sync-down: not used.
    Trash,
    /// sync-up: permanently delete remote extras.
    Permanent,
    /// sync-down: remove local extra files from disk.
    Remove,
}

/// Parse the optional `--delete[=MODE]` flag for the given direction.
fn parse_delete(delete: Option<&str>, up: bool) -> Result<DeleteMode> {
    match delete {
        None => Ok(DeleteMode::None),
        Some(m) => {
            let m = m.trim().to_lowercase();
            if up {
                match m.as_str() {
                    "" | "default" | "trash" => Ok(DeleteMode::Trash),
                    "permanent" | "permanently" => Ok(DeleteMode::Permanent),
                    other => Err(anyhow!(
                        "invalid --delete mode for sync-up: {other} (use `trash` or `permanent`)"
                    )),
                }
            } else {
                match m.as_str() {
                    "" | "default" | "remove" => Ok(DeleteMode::Remove),
                    "trash" => Err(anyhow!(
                        "--delete=trash (OS trash) is not supported yet; use `--delete` to remove local files"
                    )),
                    other => Err(anyhow!(
                        "invalid --delete mode for sync-down: {other} (use `remove`)"
                    )),
                }
            }
        }
    }
}

// ---- shared tree model ----

// `LocalFile`/`RemoteFile`, `walk_local` and `build_remote_tree` are also reused
// by `compare` (folder mode), which needs the exact same local/remote tree
// walk sync-up/sync-down already do — hence `pub(crate)` rather than private.

pub(crate) struct LocalFile {
    /// Rel path as it is on disk. The map holding the file may be keyed
    /// differently — see [`key_by_drive_name`].
    pub(crate) rel: String,
    pub(crate) abs: PathBuf,
    pub(crate) size: u64,
    pub(crate) mtime: i64,
}

pub(crate) struct RemoteFile {
    /// Rel path under the name Drive shows (`plainName` + `type`); the
    /// inventory itself is keyed by [`file_key_rel`] of it.
    pub(crate) rel: String,
    pub(crate) uuid: String,
    pub(crate) size: u64,
    pub(crate) mtime: i64,
    pub(crate) file_id: Option<String>,
    pub(crate) bucket: String,
    /// When the record was created / last written server-side (`createdAt` /
    /// `updatedAt`, epoch secs, 0 when absent) — see [`uploaded_already`].
    pub(crate) created: i64,
    pub(crate) updated: i64,
}

/// A remote file or folder left out of the inventory because its name can't
/// be one local path component (`..`, contains `/`, absolute, ... — see
/// `paths::local_component`). A folder's whole subtree is left out with it.
pub(crate) struct UnsafeName {
    /// Rel path of the folder holding it (`""` = the inventory root).
    pub(crate) parent: String,
    /// The raw remote name, as the server sent it.
    pub(crate) name: String,
    pub(crate) is_folder: bool,
    pub(crate) reason: String,
}

impl UnsafeName {
    /// Display path — the raw name joined on, so it may well contain `/`.
    pub(crate) fn rel(&self) -> String {
        join_rel(&self.parent, &self.name)
    }
}

/// Everything `build_remote_tree` found under a folder: [`file_key_rel`] →
/// file, rel-path → folder uuid (with `""` = the root), the entries skipped as
/// [`UnsafeName`]s, and the files left out because their names map to the
/// same key.
#[derive(Default)]
pub(crate) struct RemoteInventory {
    pub(crate) files: HashMap<String, RemoteFile>,
    pub(crate) dirs: HashMap<String, String>,
    pub(crate) unsafe_names: Vec<UnsafeName>,
    pub(crate) collisions: Vec<NameCollision>,
}

/// True if local `rel` is, or sits under, an entry that was skipped as
/// unsafe — e.g. a local `a\b` on Linux next to a remote `a\b`. Such a
/// local item must neither be deleted (its remote twin was only hidden,
/// not absent) nor uploaded again (it would duplicate that twin). Matched
/// per component, so a remote folder named `p/q` never shadows a real
/// local `p/q` — local names can't contain `/`.
pub(crate) fn shadowed(unsafe_names: &[UnsafeName], rel: &str) -> bool {
    if unsafe_names.is_empty() || rel.is_empty() {
        return false;
    }
    let mut at = rel;
    loop {
        if unsafe_names
            .iter()
            .any(|u| u.parent == dirname(at) && u.name == basename(at))
        {
            return true;
        }
        match at.rfind('/') {
            Some(i) => at = &at[..i],
            None => return false,
        }
    }
}

/// `true` if `name` (under `parent`) may go into the inventory; otherwise
/// records it in `out` and returns `false`.
fn admit_name(parent: &str, name: &str, is_folder: bool, out: &mut Vec<UnsafeName>) -> bool {
    match crate::paths::local_component(name) {
        Ok(_) => true,
        Err(e) => {
            out.push(UnsafeName {
                parent: parent.to_string(),
                name: name.to_string(),
                is_folder,
                reason: format!("{e:#}"),
            });
            false
        }
    }
}

/// The key a file name is matched under between a local tree and a Drive
/// listing: the name with [`crate::paths::drive_file_name`] applied until it
/// stops changing. An upload stores a local `foo.` as `foo` and `a..` as
/// `a.`, so a local name and the Drive name it uploads to must meet on one
/// key — and so must a Drive name and the local file a download makes of it
/// (`a.` downloads as `a.`). Keys only ever lose trailing dots, so `foo`,
/// `foo.` and `foo..` all share the key `foo`.
pub(crate) fn file_key(name: &str) -> String {
    let mut cur = name.to_string();
    loop {
        let next = crate::paths::drive_file_name(&cur);
        if next == cur {
            return cur;
        }
        cur = next;
    }
}

/// [`file_key`] of a rel path's last component; folders are kept verbatim
/// (their names are never split).
pub(crate) fn file_key_rel(rel: &str) -> String {
    join_rel(&dirname(rel), &file_key(basename(rel)))
}

/// Files that all map to the same [`file_key_rel`] on one side (`foo` and
/// `foo.` locally, or on Drive): none of them can be synced or compared, and
/// nothing on the other side is created, replaced or deleted on their account.
pub(crate) struct NameCollision {
    /// The shared key.
    pub(crate) key: String,
    /// The colliding rel paths, sorted.
    pub(crate) names: Vec<String>,
    /// `true` for files on Drive, `false` for local ones.
    pub(crate) remote: bool,
}

impl NameCollision {
    pub(crate) fn reason(&self) -> String {
        if self.remote {
            format!(
                "Drive files {} can't be told apart locally (all match {})",
                self.names.join(", "),
                self.key
            )
        } else {
            format!(
                "local files {} would all be stored on Drive as {}",
                self.names.join(", "),
                self.key
            )
        }
    }
}

/// Group `items` by [`file_key_rel`] of their rel path; a key shared by more
/// than one item becomes a [`NameCollision`] and none of its items are kept.
fn key_files<T>(
    items: impl IntoIterator<Item = T>,
    rel_of: impl Fn(&T) -> &str,
    remote: bool,
) -> (HashMap<String, T>, Vec<NameCollision>) {
    let mut groups: HashMap<String, Vec<T>> = HashMap::new();
    for it in items {
        groups.entry(file_key_rel(rel_of(&it))).or_default().push(it);
    }
    let mut keyed = HashMap::new();
    let mut collisions = Vec::new();
    for (key, mut group) in groups {
        if group.len() == 1 {
            keyed.insert(key, group.pop().unwrap());
        } else {
            let mut names: Vec<String> = group.iter().map(|it| rel_of(it).to_string()).collect();
            names.sort();
            collisions.push(NameCollision { key, names, remote });
        }
    }
    collisions.sort_by(|a, b| a.key.cmp(&b.key));
    (keyed, collisions)
}

/// Re-key a [`walk_local`] result by [`file_key_rel`], the key the remote
/// inventory uses. Local files sharing a key are taken out and returned as
/// [`NameCollision`]s instead.
pub(crate) fn key_by_drive_name(
    files: HashMap<String, LocalFile>,
) -> (HashMap<String, LocalFile>, Vec<NameCollision>) {
    key_files(files.into_values(), |lf| lf.rel.as_str(), false)
}

/// `sync up`'s "is the remote copy current" test.
///
/// Plain [`changed`] compares against `modificationTime`, which a replace in
/// place (`PUT /files/{uuid}`, how `sync up` updates a changed file) leaves
/// at the *previous* content's value — core's `replace_file` doesn't send
/// one. So an entry written again after it was created (`updatedAt` past
/// `createdAt`) also counts as current when the local file was last modified
/// after the recorded `modificationTime` but no later than that write: the
/// write already carried this content. A fresh entry, untouched since its
/// create, is judged on `modificationTime` alone.
fn uploaded_already(lf: &LocalFile, rf: &RemoteFile) -> bool {
    if !changed(lf.size, lf.mtime, rf.size, rf.mtime) {
        return true;
    }
    let rewritten = rf.created > 0 && rf.updated > rf.created + MTIME_TOL_SECS;
    lf.size == rf.size && rewritten && lf.mtime > rf.mtime && lf.mtime <= rf.updated + MTIME_TOL_SECS
}

fn systime_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn rfc3339_secs(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp())
        .unwrap_or(0)
}

fn to_rfc3339(t: SystemTime) -> String {
    let dt: DateTime<Utc> = t.into();
    dt.to_rfc3339()
}

fn dirname(rel: &str) -> String {
    match rel.rfind('/') {
        Some(i) => rel[..i].to_string(),
        None => String::new(),
    }
}

fn basename(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[i + 1..],
        None => rel,
    }
}

fn join_rel(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else {
        format!("{base}/{name}")
    }
}

/// True if `rel` sits inside any of `dirs` (i.e. some `dir/` is a prefix). Used to
/// skip files/subfolders already covered by a pruned parent folder.
fn under_any(rel: &str, dirs: &[String]) -> bool {
    dirs.iter().any(|d| rel.starts_with(&format!("{d}/")))
}

/// True if the file content is considered changed (source vs destination).
fn changed(a_size: u64, a_mtime: i64, b_size: u64, b_mtime: i64) -> bool {
    a_size != b_size || (a_mtime - b_mtime).abs() > MTIME_TOL_SECS
}

pub(crate) fn value_size(v: &Value) -> u64 {
    match v {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Recursively walk a local directory tree, keyed by POSIX rel path (relative to
/// `root`). Skips symlinks and ixr's own partial-download files
/// ([`crate::part_file::is_part_file_name`]). Collects files (with size + mtime)
/// and every subdirectory rel path.
/// `exclude_empty` skips zero-byte files instead of including them (only
/// meaningful for the upload-direction walk in `sync_up` — Internxt's
/// free/legacy plans reject empty files server-side with HTTP 402).
pub(crate) fn walk_local(
    root: &Path,
    current: &Path,
    rel: &str,
    exclude_empty: bool,
    files: &mut HashMap<String, LocalFile>,
    dirs: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(current) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = match path.file_name().and_then(|s| s.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        // A partial download left by an interrupted ixr run is not user data.
        if meta.is_file() && crate::part_file::is_part_file_name(&name) {
            continue;
        }
        let child_rel = join_rel(rel, &name);
        if meta.is_dir() {
            dirs.push(child_rel.clone());
            walk_local(root, &path, &child_rel, exclude_empty, files, dirs);
        } else if meta.is_file() {
            if exclude_empty && meta.len() == 0 {
                continue;
            }
            let mtime = meta.modified().map(systime_secs).unwrap_or(0);
            files.insert(
                child_rel.clone(),
                LocalFile {
                    rel: child_rel,
                    abs: path,
                    size: meta.len(),
                    mtime,
                },
            );
        }
    }
}

/// Read one folder's files (all pages), as (rel path, record) pairs.
///
async fn collect_folder_files(
    api: &DriveApi,
    token: &str,
    rel: &str,
    uuid: &str,
    unsafe_out: &mut Vec<UnsafeName>,
) -> Result<Vec<(String, RemoteFile)>> {
    let mut files: Vec<(String, RemoteFile)> = Vec::new();
    // Core's cursor listing already drops non-EXISTS (trashed/removed) items.
    for it in &api.list_folder_subfiles(token, uuid).await? {
        let plain = it.get("plainName").and_then(|s| s.as_str()).unwrap_or("");
        let ftype = it.get("type").and_then(|s| s.as_str()).unwrap_or("");
        let fuuid = it.get("uuid").and_then(|s| s.as_str()).unwrap_or("");
        if fuuid.is_empty() {
            continue;
        }
        let name = crate::paths::join_file_name(plain, ftype);
        if !admit_name(rel, &name, false, unsafe_out) {
            continue;
        }
        let crel = join_rel(rel, &name);
        let mtime = it
            .get("modificationTime")
            .and_then(|s| s.as_str())
            .or_else(|| it.get("updatedAt").and_then(|s| s.as_str()))
            .map(rfc3339_secs)
            .unwrap_or(0);
        files.push((
            crel.clone(),
            RemoteFile {
                rel: crel,
                uuid: fuuid.to_string(),
                size: it.get("size").map(value_size).unwrap_or(0),
                mtime,
                file_id: it
                    .get("fileId")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                bucket: it.get("bucket").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                created: it.get("createdAt").and_then(|s| s.as_str()).map(rfc3339_secs).unwrap_or(0),
                updated: it.get("updatedAt").and_then(|s| s.as_str()).map(rfc3339_secs).unwrap_or(0),
            },
        ));
    }
    Ok(files)
}

/// Build the remote inventory rooted at `root_uuid` (see [`RemoteInventory`]).
/// Entries whose names can't be a local path component are left out and
/// listed in `unsafe_names` instead — callers report them, never act on them.
///
/// A folder-by-folder walk: one paginated subfolder listing plus one paginated
/// subfile listing per folder, strictly sequential, because a folder is only
/// known once the listing that discovered it comes back. (The one-request
/// `/folders/{uuid}/tree` endpoint this used to try first is retired: HTTP 410
/// `ENDPOINT_DEPRECATED`.)
pub(crate) async fn build_remote_tree(
    api: &DriveApi,
    token: &str,
    root_uuid: &str,
) -> Result<RemoteInventory> {
    let mut inv = RemoteInventory::default();
    inv.dirs.insert(String::new(), root_uuid.to_string());

    let mut stack = vec![(String::new(), root_uuid.to_string())];
    while let Some((rel, uuid)) = stack.pop() {
        // Subfolders (all pages).
        {
            let items = api.list_folder_subfolders(token, &uuid).await?;
            for it in &items {
                let name = it.get("plainName").and_then(|s| s.as_str()).unwrap_or("");
                let cuuid = it.get("uuid").and_then(|s| s.as_str()).unwrap_or("");
                if cuuid.is_empty() || !admit_name(&rel, name, true, &mut inv.unsafe_names) {
                    continue;
                }
                let crel = join_rel(&rel, name);
                inv.dirs.insert(crel.clone(), cuuid.to_string());
                stack.push((crel, cuuid.to_string()));
            }
        }
        // Subfiles (all pages).
        let found = collect_folder_files(api, token, &rel, &uuid, &mut inv.unsafe_names).await?;
        inv.files.extend(found);
    }
    // Files are keyed by the name Drive shows; re-key by `file_key_rel` so
    // they meet local files on the same key.
    let (files, collisions) = key_files(std::mem::take(&mut inv.files).into_values(), |rf| rf.rel.as_str(), true);
    inv.files = files;
    inv.collisions = collisions;
    Ok(inv)
}

// ---- action recording ----

#[derive(Default)]
struct Summary {
    actions: Mutex<Vec<Value>>,
    transferred: AtomicU64,
    deleted: AtomicU64,
    failed: AtomicU64,
}

impl Summary {
    /// Record an item's outcome. `reason` should be `Some(..)` whenever `ok` is
    /// `false` — it's the only place the failure detail survives; every other
    /// mention of it is a `pb.println`/`output::status` line that indicatif (or
    /// a non-tty stderr) can silently swallow on a piped/scripted/CI run.
    fn record(&self, action: &str, path: &str, ok: bool, reason: Option<&str>) {
        self.actions
            .lock()
            .unwrap()
            .push(json!({ "action": action, "path": path, "ok": ok, "reason": reason }));
    }
}

/// Record every [`UnsafeName`] as a `kind` action carrying its reason. As a
/// failure when `failed` (sync down / download: the item wasn't fetched),
/// otherwise as an ok-but-skipped entry (sync up: nothing local was lost).
fn record_unsafe(s: &Summary, kind: &str, unsafe_names: &[UnsafeName], failed: bool) {
    for u in unsafe_names {
        s.record(kind, &u.rel(), !failed, Some(&u.reason));
        if failed {
            s.failed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Record every file of every [`NameCollision`] as a failed `kind`.
fn record_collisions(s: &Summary, kind: &str, collisions: &[NameCollision]) {
    for c in collisions {
        let reason = c.reason();
        for name in &c.names {
            s.record(kind, name, false, Some(&reason));
            s.failed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Format one line per failed action for the plain-text failure listing, e.g.
/// `"  upload path/to/file: HTTP 402 Payment Required"`. Pulled out of
/// `emit_summary` so it's directly unit-testable without capturing stdout.
fn failed_lines(actions: &[Value]) -> Vec<String> {
    actions
        .iter()
        .filter(|entry| !entry.get("ok").and_then(|v| v.as_bool()).unwrap_or(true))
        .map(|entry| {
            let action = entry.get("action").and_then(|v| v.as_str()).unwrap_or("");
            let path = entry.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let reason = entry.get("reason").and_then(|v| v.as_str()).unwrap_or("unknown error");
            format!("  {action} {path}: {reason}")
        })
        .collect()
}

fn emit_summary(dry_run: bool, skipped: u64, s: &Summary) {
    let actions = s.actions.lock().unwrap();
    let transferred = s.transferred.load(Ordering::Relaxed);
    let deleted = s.deleted.load(Ordering::Relaxed);
    let failed = s.failed.load(Ordering::Relaxed);
    if output::is_json() {
        output::emit(
            "",
            json!({
                "success": failed == 0,
                "dryRun": dry_run,
                "transferred": transferred,
                "deleted": deleted,
                "skipped": skipped,
                "failed": failed,
                "actions": *actions,
            }),
        );
    } else {
        let verb = if dry_run { "Planned" } else { "Done" };
        output::status(&format!(
            "{verb}: {transferred} transferred, {deleted} deleted, {skipped} unchanged, {failed} failed."
        ));
        // Independent of any `pb.println`/`output::status` line already printed
        // for each failure as it happened: indicatif fully hides a ProgressBar's
        // println output (not just the animated bar) whenever stderr isn't a real
        // terminal, so on a piped/redirected/scripted run those per-item lines
        // never appear. This uses plain `println!` (via `output::status`), so the
        // reason for every failure is guaranteed visible here at least once.
        if failed > 0 {
            output::status("Failed items:");
            for line in failed_lines(&actions) {
                output::status(&line);
            }
        }
    }
}

// ---- sync-up: make remote match local ----

#[allow(clippy::too_many_arguments)]
pub async fn sync_up(
    local: &str,
    remote: Option<&str>,
    remote_path: Option<&str>,
    delete: Option<&str>,
    dry_run: bool,
    exclude_empty_files: bool,
    limit_args: &crate::upload_limit::UploadLimitArgs,
) -> Result<()> {
    let mode = parse_delete(delete, true)?;
    let creds = Arc::new(auth::get_auth_details().await?);
    let limit = crate::upload_limit::resolve(limit_args, &creds).await?;

    let root = Path::new(local);
    let md = std::fs::metadata(root).map_err(|_| anyhow!("Not a directory: {local}"))?;
    if !md.is_dir() {
        return Err(anyhow!("Not a directory: {local}"));
    }
    let remote_uuid = {
        let api = DriveApi::for_credentials(&creds);
        crate::paths::resolve_opt(
            &api,
            &creds.token,
            creds.root_folder(),
            remote,
            remote_path,
            crate::paths::Expect::Folder,
        )
        .await?
        .unwrap_or_else(|| creds.root_folder().to_string())
    };

    let mut local_files = HashMap::new();
    let mut local_dirs = Vec::new();
    walk_local(root, root, "", exclude_empty_files, &mut local_files, &mut local_dirs);

    output::status("Scanning remote tree...");
    let api = DriveApi::for_credentials(&creds);
    let RemoteInventory {
        files: remote_files,
        dirs: mut remote_dirs,
        unsafe_names,
        collisions: remote_collisions,
    } = build_remote_tree(&api, &creds.token, &remote_uuid).await?;
    // Remote entries with names that can't be local ones are left alone in
    // both directions: never deleted as "missing locally" (they're simply not
    // in `remote_*`), and any local look-alike isn't uploaded next to them.
    for u in &unsafe_names {
        output::status(&format!("Skipping remote {}: {}", u.rel(), u.reason));
    }
    local_files.retain(|rel, _| !shadowed(&unsafe_names, rel));
    local_dirs.retain(|rel| !shadowed(&unsafe_names, rel));
    // From here on local files are keyed like the remote ones (`file_key_rel`:
    // a local `foo.` is the `foo` it uploads as). A key shared by several
    // files on either side is left alone on both.
    let (mut local_files, mut collisions) = key_by_drive_name(local_files);
    collisions.extend(remote_collisions);
    for c in &collisions {
        output::status(&format!("Skipping {}: {}", c.names.join(", "), c.reason()));
    }
    let collided: HashSet<String> = collisions.iter().map(|c| c.key.clone()).collect();
    local_files.retain(|key, _| !collided.contains(key));

    // Classify local files: new uploads vs. changed re-uploads vs. skips.
    let mut to_upload: Vec<(String, u64)> = Vec::new(); // (rel, size)
    let mut reupload_old: HashMap<String, String> = HashMap::new(); // rel -> old remote uuid
    let mut skipped = 0u64;
    for (rel, lf) in &local_files {
        match remote_files.get(rel) {
            Some(rf) => {
                if !uploaded_already(lf, rf) {
                    reupload_old.insert(rel.clone(), rf.uuid.clone());
                    to_upload.push((rel.clone(), lf.size));
                } else {
                    skipped += 1;
                }
            }
            None => to_upload.push((rel.clone(), lf.size)),
        }
    }
    // Destination-only items → optional prune. Folders first (top-most extra dirs;
    // trashing one cascades its whole subtree), then standalone extra files.
    let mut to_delete: Vec<(String, String, bool)> = Vec::new(); // (rel, uuid, is_folder)
    if mode != DeleteMode::None {
        let local_dir_set: HashSet<&str> = local_dirs.iter().map(|s| s.as_str()).collect();
        let mut pruned_dirs: Vec<String> = Vec::new();
        for (rel, uuid) in &remote_dirs {
            if rel.is_empty() || local_dir_set.contains(rel.as_str()) {
                continue; // root, or a folder that also exists locally
            }
            // Extra folder. Keep only the top-most ones (parent exists locally / is root).
            let parent = dirname(rel);
            if parent.is_empty() || local_dir_set.contains(parent.as_str()) {
                pruned_dirs.push(rel.clone());
                to_delete.push((rel.clone(), uuid.clone(), true));
            }
        }
        for (rel, rf) in &remote_files {
            if local_files.contains_key(rel) || collided.contains(rel) || under_any(rel, &pruned_dirs) {
                continue;
            }
            to_delete.push((rel.clone(), rf.uuid.clone(), false));
        }
    }

    if dry_run {
        let s = Summary::default();
        record_unsafe(&s, "skip", &unsafe_names, false);
        record_collisions(&s, "upload", &collisions);
        for (rel, _) in &to_upload {
            let kind = if reupload_old.contains_key(rel) { "reupload" } else { "upload" };
            output::status(&format!("{kind}: {rel}"));
            s.record(kind, rel, true, None);
            s.transferred.fetch_add(1, Ordering::Relaxed);
        }
        for (rel, _, is_folder) in &to_delete {
            let tag = if *is_folder { "delete-remote-folder" } else { "delete-remote" };
            output::status(&format!("{tag}: {rel}"));
            s.record(tag, rel, true, None);
            s.deleted.fetch_add(1, Ordering::Relaxed);
        }
        emit_summary(true, skipped, &s);
        return Ok(());
    }

    // Ensure every needed remote folder exists (parents before children).
    local_dirs.sort_by_key(|d| d.matches('/').count());
    for dir in &local_dirs {
        if remote_dirs.contains_key(dir) {
            continue;
        }
        let parent = dirname(dir);
        let parent_uuid = match remote_dirs.get(&parent) {
            Some(u) => u.clone(),
            None => {
                output::status(&format!("Parent folder missing for {dir}, skipping"));
                continue;
            }
        };
        match create_folder_with_retry(&api, &creds.token, basename(dir), &parent_uuid).await? {
            Some(uuid) => {
                remote_dirs.insert(dir.clone(), uuid);
            }
            None => output::status(&format!("Folder {dir} already exists but was not listed")),
        }
    }
    let remote_dirs = Arc::new(remote_dirs);
    let reupload_old = Arc::new(reupload_old);

    let total_bytes: u64 = to_upload.iter().map(|(_, s)| *s).sum();
    let pb = output::progress_bar(total_bytes, "Uploading");
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRANSFERS));
    let summary = Arc::new(Summary::default());
    record_unsafe(&summary, "skip", &unsafe_names, false);
    record_collisions(&summary, "upload", &collisions);
    let mut handles = Vec::new();

    for (rel, _size) in to_upload {
        let parent_rel = dirname(&rel);
        let parent_uuid = match remote_dirs.get(&parent_rel) {
            Some(u) => u.clone(),
            None => {
                let reason = "no remote parent folder found";
                pb.println(format!("No remote parent for {rel}, skipping"));
                summary.record("upload", &rel, false, Some(reason));
                summary.failed.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let lf = local_files.get(&rel).unwrap();
        let abs = lf.abs.clone();
        let size = lf.size;
        let (plain, ftype) = crate::paths::split_file_name(basename(&lf.rel));
        if let Err(e) = limit.check(size) {
            let reason = format!("{e:#}");
            pb.println(format!("Skipping {rel}: {reason}"));
            summary.record("upload", &rel, false, Some(&reason));
            summary.failed.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let mtime = to_rfc3339(
            std::fs::metadata(&abs)
                .and_then(|m| m.modified())
                .unwrap_or_else(|_| SystemTime::now()),
        );
        let old_uuid = reupload_old.get(&rel).cloned();

        let permit = sem.clone().acquire_owned().await.unwrap();
        let net = net.clone();
        let creds = creds.clone();
        let pb = pb.clone();
        let summary = summary.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let api = DriveApi::for_credentials(&creds);
            let res = upload_one(
                &net, &api, &creds, &abs, size, &parent_uuid, &plain, &ftype, &mtime, old_uuid, &pb,
            )
            .await;
            match res {
                Ok(()) => {
                    summary.transferred.fetch_add(1, Ordering::Relaxed);
                    summary.record("upload", &rel, true, None);
                    pb.println(format!("Uploaded {rel}"));
                }
                Err(e) => {
                    let reason = format!("{e:#}");
                    summary.failed.fetch_add(1, Ordering::Relaxed);
                    summary.record("upload", &rel, false, Some(&reason));
                    pb.println(format!("Failed {rel}: {reason}"));
                }
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    pb.finish_and_clear();

    // Deletes (sequential; low volume, keeps output readable).
    for (rel, uuid, is_folder) in to_delete {
        let ty = if is_folder { "folder" } else { "file" };
        let res = match (mode, is_folder) {
            (DeleteMode::Permanent, true) => api.delete_folder(&creds.token, &uuid).await,
            (DeleteMode::Permanent, false) => api.delete_file(&creds.token, &uuid).await,
            (_, _) => {
                api.trash_items(&creds.token, json!([{ "uuid": uuid, "type": ty }]))
                    .await
            }
        };
        let tag = if is_folder { "delete-remote-folder" } else { "delete-remote" };
        match res {
            Ok(()) => {
                summary.deleted.fetch_add(1, Ordering::Relaxed);
                summary.record(tag, &rel, true, None);
                output::status(&format!("Deleted remote {ty} {rel}"));
            }
            Err(e) => {
                let reason = format!("{e:#}");
                summary.failed.fetch_add(1, Ordering::Relaxed);
                summary.record(tag, &rel, false, Some(&reason));
                output::status(&format!("Failed to delete remote {ty} {rel}: {reason}"));
            }
        }
    }

    emit_summary(false, skipped, &summary);
    // emit_summary already reported the failure count (and, in JSON mode, the
    // full per-item detail) — exit non-zero here rather than returning Err,
    // which would print a second, conflicting message via main's error path.
    if summary.failed.load(Ordering::Relaxed) > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Upload a single local file to `parent_uuid` as `plain`.`ftype`. On a
/// re-upload the new content is uploaded first and then put into the existing
/// entry `old_uuid` in place (uuid, shares and version history kept), the way
/// `upload file --overwrite` does — so a failed or interrupted upload leaves
/// the old remote file untouched. Only an empty replacement goes through
/// core's trash-and-recreate (with rollback), as an entry can't point at an
/// empty `fileId`.
#[allow(clippy::too_many_arguments)]
async fn upload_one(
    net: &NetworkApi,
    api: &DriveApi,
    creds: &Credentials,
    abs: &Path,
    size: u64,
    parent_uuid: &str,
    plain: &str,
    ftype: &str,
    modification: &str,
    old_uuid: Option<String>,
    pb: &indicatif::ProgressBar,
) -> Result<()> {
    let mut file_id = String::new();
    if size > 0 {
        file_id = upload_file_to_network(
            net,
            creds.bucket(),
            creds.mnemonic(),
            abs,
            size,
            Some(crate::output::bar_sink(pb)),
        )
        .await?;
    }
    let name = crate::paths::join_file_name(plain, ftype);
    let on_retry = |n: usize, e: &anyhow::Error| {
        pb.println(format!("Retrying {name} (attempt {}): {e:#}", n + 1))
    };
    match old_uuid {
        Some(uuid) if !file_id.is_empty() => {
            crate::commands::replace_entry_retrying(api, &creds.token, &uuid, &file_id, size, on_retry)
                .await?;
        }
        Some(uuid) => {
            api.replace_file_or_recreate(
                &creds.token,
                &uuid,
                &file_id,
                size,
                plain,
                ftype,
                parent_uuid,
                creds.bucket(),
                modification,
                modification,
            )
            .await?;
        }
        None => {
            crate::commands::create_entry_retrying(
                api,
                &creds.token,
                plain,
                ftype,
                size,
                parent_uuid,
                &file_id,
                creds.bucket(),
                modification,
                modification,
                on_retry,
            )
            .await?;
        }
    }
    Ok(())
}

// ---- sync-down: make local match remote ----

pub async fn sync_down(
    local: &str,
    remote: Option<&str>,
    remote_path: Option<&str>,
    delete: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let mode = parse_delete(delete, false)?;
    let creds = Arc::new(auth::get_auth_details().await?);

    let root = PathBuf::from(local);
    if root.exists() && !root.is_dir() {
        return Err(anyhow!("Not a directory: {local}"));
    }

    // `//` / `//backups`: mirror each real child into its own local subdir
    // (`Drive/`, `Backups/<device>/`) via a recursive call per leaf, same
    // delete/dry-run mode throughout. Depth is always exactly 1 (a leaf's
    // own `remote_path` is never virtual), boxed only because `async fn`
    // can't self-recurse unboxed.
    if let Some(node) = crate::paths::virtual_node_for(remote_path) {
        let api = DriveApi::for_credentials(&creds);
        let leaves = crate::paths::flatten_virtual(&api, &creds.token, creds.root_folder(), &node).await?;
        for (subdir, uuid) in leaves {
            let local_subdir = crate::paths::join_local(&root, &subdir)?;
            Box::pin(sync_down(&local_subdir.display().to_string(), Some(&uuid), None, delete, dry_run)).await?;
        }
        return Ok(());
    }

    let remote_uuid = {
        let api = DriveApi::for_credentials(&creds);
        crate::paths::resolve_opt(
            &api,
            &creds.token,
            creds.root_folder(),
            remote,
            remote_path,
            crate::paths::Expect::Folder,
        )
        .await?
        .unwrap_or_else(|| creds.root_folder().to_string())
    };

    output::status("Scanning remote tree...");
    let api = DriveApi::for_credentials(&creds);
    let RemoteInventory {
        files: remote_files,
        dirs: remote_dirs,
        unsafe_names,
        collisions: remote_collisions,
    } = build_remote_tree(&api, &creds.token, &remote_uuid).await?;

    let mut local_files = HashMap::new();
    let mut local_dirs = Vec::new();
    if root.is_dir() {
        walk_local(&root, &root, "", false, &mut local_files, &mut local_dirs);
    }
    // A remote entry skipped for its name isn't "gone": keep any local
    // look-alike out of the `--delete` pass (and out of the plan entirely).
    local_files.retain(|rel, _| !shadowed(&unsafe_names, rel));
    local_dirs.retain(|rel| !shadowed(&unsafe_names, rel));
    // Local files keyed like the remote ones, as in `sync up`: a local `foo.`
    // is the remote `foo`. A key shared by several files on either side is
    // neither downloaded nor removed.
    let (mut local_files, mut collisions) = key_by_drive_name(local_files);
    collisions.extend(remote_collisions);
    let collided: HashSet<String> = collisions.iter().map(|c| c.key.clone()).collect();
    local_files.retain(|key, _| !collided.contains(key));

    // Classify remote files: new downloads vs. changed re-downloads vs. skips.
    let mut to_download: Vec<String> = Vec::new();
    let mut skipped = 0u64;
    for (rel, rf) in &remote_files {
        match local_files.get(rel) {
            Some(lf) => {
                if changed(rf.size, rf.mtime, lf.size, lf.mtime) {
                    to_download.push(rel.clone());
                } else {
                    skipped += 1;
                }
            }
            None => to_download.push(rel.clone()),
        }
    }
    // Local-only items → optional prune. Top-most extra dirs first (removing one
    // takes its whole subtree), then standalone extra files.
    let mut to_delete: Vec<(String, PathBuf, bool)> = Vec::new(); // (rel, local path, is_folder)
    if mode != DeleteMode::None {
        let remote_dir_set: HashSet<&str> = remote_dirs.keys().map(|s| s.as_str()).collect();
        let mut pruned_dirs: Vec<String> = Vec::new();
        for dir in &local_dirs {
            if remote_dir_set.contains(dir.as_str()) {
                continue; // folder also exists remotely
            }
            let parent = dirname(dir);
            if parent.is_empty() || remote_dir_set.contains(parent.as_str()) {
                pruned_dirs.push(dir.clone());
                to_delete.push((dir.clone(), root.join(dir), true));
            }
        }
        for (rel, lf) in &local_files {
            if remote_files.contains_key(rel) || under_any(rel, &pruned_dirs) {
                continue;
            }
            to_delete.push((lf.rel.clone(), lf.abs.clone(), false));
        }
    }

    if dry_run {
        let s = Summary::default();
        record_unsafe(&s, "download", &unsafe_names, true);
        record_collisions(&s, "download", &collisions);
        for rel in &to_download {
            let kind = if local_files.contains_key(rel) { "redownload" } else { "download" };
            output::status(&format!("{kind}: {rel}"));
            s.record(kind, rel, true, None);
            s.transferred.fetch_add(1, Ordering::Relaxed);
        }
        for (rel, _, is_folder) in &to_delete {
            let tag = if *is_folder { "delete-local-folder" } else { "delete-local" };
            output::status(&format!("{tag}: {rel}"));
            s.record(tag, rel, true, None);
            s.deleted.fetch_add(1, Ordering::Relaxed);
        }
        emit_summary(true, skipped, &s);
        return Ok(());
    }

    // Create local directory tree (parents before children).
    let mut ordered_dirs: Vec<&String> = remote_dirs.keys().filter(|d| !d.is_empty()).collect();
    ordered_dirs.sort_by_key(|d| d.matches('/').count());
    for dir in ordered_dirs {
        // Every name in the inventory already passed `local_component`;
        // `join_local` re-checks containment on the assembled path.
        if let Ok(p) = crate::paths::join_local(&root, dir) {
            let _ = std::fs::create_dir_all(p);
        }
    }
    std::fs::create_dir_all(&root)?;

    let total_bytes: u64 = to_download
        .iter()
        .filter_map(|rel| remote_files.get(rel).map(|rf| rf.size))
        .sum();
    let pb = output::progress_bar(total_bytes, "Downloading");
    let net = crate::net_client::network_api(creds.net_user(), creds.net_pass());
    let remote_files = Arc::new(remote_files);
    let root = Arc::new(root);
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TRANSFERS));
    let summary = Arc::new(Summary::default());
    for u in &unsafe_names {
        pb.println(format!("Skipping remote {}: {}", u.rel(), u.reason));
    }
    record_unsafe(&summary, "download", &unsafe_names, true);
    for c in &collisions {
        pb.println(format!("Skipping {}: {}", c.names.join(", "), c.reason()));
    }
    record_collisions(&summary, "download", &collisions);
    let mut handles = Vec::new();

    for rel in to_download {
        // A changed file is rewritten where it already is locally, under its
        // local name (which may differ from the Drive one, e.g. `foo.`).
        // A new one takes the name Drive shows.
        let existing = local_files.get(&rel).map(|lf| lf.abs.clone());
        let permit = sem.clone().acquire_owned().await.unwrap();
        let net = net.clone();
        let creds = creds.clone();
        let pb = pb.clone();
        let summary = summary.clone();
        let remote_files = remote_files.clone();
        let root = root.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            let rf = remote_files.get(&rel).unwrap();
            let dest = match existing {
                Some(abs) => Ok(abs),
                None => crate::paths::join_local(&root, &rf.rel),
            };
            let res = match dest {
                Ok(dest) => download_one(&net, &creds, rf, &dest, &pb).await,
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => {
                    summary.transferred.fetch_add(1, Ordering::Relaxed);
                    summary.record("download", &rel, true, None);
                    pb.println(format!("Downloaded {rel}"));
                }
                Err(e) => {
                    let reason = format!("{e:#}");
                    summary.failed.fetch_add(1, Ordering::Relaxed);
                    summary.record("download", &rel, false, Some(&reason));
                    pb.println(format!("Failed {rel}: {reason}"));
                }
            }
        }));
    }
    for h in handles {
        let _ = h.await;
    }
    pb.finish_and_clear();

    // Deletes (sequential).
    for (rel, path, is_folder) in to_delete {
        let res = if is_folder {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        let (tag, what) = if is_folder {
            ("delete-local-folder", "folder")
        } else {
            ("delete-local", "file")
        };
        match res {
            Ok(()) => {
                summary.deleted.fetch_add(1, Ordering::Relaxed);
                summary.record(tag, &rel, true, None);
                output::status(&format!("Removed local {what} {rel}"));
            }
            Err(e) => {
                let reason = format!("{e:#}");
                summary.failed.fetch_add(1, Ordering::Relaxed);
                summary.record(tag, &rel, false, Some(&reason));
                output::status(&format!("Failed to remove local {what} {rel}: {reason}"));
            }
        }
    }

    emit_summary(false, skipped, &summary);
    // emit_summary already reported the failure count (and, in JSON mode, the
    // full per-item detail) — exit non-zero here rather than returning Err,
    // which would print a second, conflicting message via main's error path.
    if summary.failed.load(Ordering::Relaxed) > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Recursively download a remote Drive folder into a local directory (a subfolder
/// named after the Drive folder is created inside `directory`). One-shot; reuses
/// `sync_down`'s tree diff so a re-run only re-fetches changed files.
pub async fn download_folder(
    id: Option<&str>,
    path: Option<&str>,
    directory: Option<&str>,
    overwrite: bool,
) -> Result<()> {
    let creds = auth::get_auth_details().await?;
    let api = DriveApi::for_credentials(&creds);
    let dir = directory.filter(|d| !d.trim().is_empty()).unwrap_or(".");

    // `//` / `//backups`: no single folder to download — fan out into one
    // `download_one_folder` per real child, each into its own subdir
    // (`Drive/`, `Backups/<device>/`), reusing the same single-folder path
    // (and `sync_down`'s tree diff) for each.
    if let Some(node) = crate::paths::virtual_node_for(path) {
        let leaves = crate::paths::flatten_virtual(&api, &creds.token, creds.root_folder(), &node).await?;
        for (subdir, uuid) in leaves {
            download_one_folder(&uuid, &crate::paths::join_local(Path::new(dir), &subdir)?, overwrite).await?;
        }
        return Ok(());
    }

    let uuid = crate::paths::resolve_opt(
        &api,
        &creds.token,
        creds.root_folder(),
        id,
        path,
        crate::paths::Expect::Folder,
    )
    .await?
    .ok_or_else(|| anyhow!("Provide the folder id (--id) or path (--path)"))?;

    let meta = api.get_folder_meta(&creds.token, &uuid).await?;
    let name = meta
        .get("plainName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid.clone());

    // The folder's own name becomes the local directory: same check as
    // everything inside it.
    let dest = crate::paths::join_local(Path::new(dir), crate::paths::local_component(&name)?)?;
    download_one_folder(&uuid, &dest, overwrite).await
}

/// Download one remote folder (by uuid) into `dest`, refusing to clobber a
/// non-empty existing directory unless `overwrite` is set.
async fn download_one_folder(uuid: &str, dest: &Path, overwrite: bool) -> Result<()> {
    let non_empty = std::fs::read_dir(dest).map(|mut d| d.next().is_some()).unwrap_or(false);
    if non_empty && !overwrite {
        return Err(anyhow!(
            "Folder already exists, use --overwrite to overwrite: {}",
            dest.display()
        ));
    }

    sync_down(&dest.display().to_string(), Some(uuid), None, None, false).await
}

/// Download + decrypt one remote file to `dest` via a temp sibling + atomic rename.
async fn download_one(
    net: &NetworkApi,
    creds: &Credentials,
    rf: &RemoteFile,
    dest: &Path,
    pb: &indicatif::ProgressBar,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Empty file: no network shard, just create it.
    if rf.size == 0 || rf.file_id.is_none() {
        tokio::fs::File::create(dest).await?;
        set_mtime(dest, rf.mtime);
        return Ok(());
    }
    let file_id = rf.file_id.as_ref().unwrap();
    let bucket = if rf.bucket.is_empty() {
        creds.bucket().to_string()
    } else {
        rf.bucket.clone()
    };

    let links = net.get_download_links(&bucket, file_id).await?;
    if matches!(links.version, None | Some(1)) {
        return Err(anyhow!("File version 1 not supported"));
    }
    let index = hex::decode(&links.index)?;
    let iv = &index[0..16];
    let key = crypto::generate_file_key(creds.mnemonic(), &bucket, &index)?;
    let mut shards = links.shards.clone();
    shards.sort_by_key(|s| s.index);

    // Removed on any early return below, or on Ctrl-C (see `part_file`).
    crate::part_file::install_interrupt_cleanup();
    let (part, mut out) = crate::part_file::PartFile::create(dest)?;

    let mut ctr = Ctr::new(&key, iv);
    for shard in &shards {
        let resp = net.download_shard_stream(&shard.url).await?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let mut bytes: Vec<u8> = chunk?.to_vec();
            ctr.apply(&mut bytes);
            out.write_all(&bytes).await?;
            pb.inc(bytes.len() as u64);
        }
    }
    out.flush().await?;
    drop(out);
    part.persist(dest).await?;
    // Stamp the remote modificationTime so subsequent syncs see it as unchanged.
    set_mtime(dest, rf.mtime);
    Ok(())
}

/// Set a file's mtime (best effort) to `secs` epoch, so downloaded files carry the
/// remote modificationTime and don't look "changed" on the next sync pass.
fn set_mtime(path: &Path, secs: i64) {
    let ft = filetime::FileTime::from_unix_time(secs, 0);
    let _ = filetime::set_file_mtime(path, ft);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Regression coverage for the bug where a failed sync item's reason was
    // never retained anywhere but a `pb.println`/`output::status` line —
    // invisible on a piped/scripted/CI run because indicatif hides a
    // ProgressBar's println output whenever stderr isn't a real terminal, and
    // because plain status lines are suppressed entirely in `--json` mode.
    // `Summary` is the single source of truth for both the final text-mode
    // failure listing and the `--json` `actions` array, so these tests exercise
    // it directly rather than needing a real network/filesystem sync run.

    #[test]
    fn record_retains_the_failure_reason() {
        let s = Summary::default();
        s.record("upload", "empty.bin", false, Some("HTTP 402 Payment Required"));
        let actions = s.actions.lock().unwrap();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["action"], "upload");
        assert_eq!(actions[0]["path"], "empty.bin");
        assert_eq!(actions[0]["ok"], false);
        assert_eq!(actions[0]["reason"], "HTTP 402 Payment Required");
    }

    #[test]
    fn record_leaves_reason_null_on_success() {
        let s = Summary::default();
        s.record("upload", "ok.bin", true, None);
        let actions = s.actions.lock().unwrap();
        assert_eq!(actions[0]["ok"], true);
        assert!(actions[0]["reason"].is_null());
    }

    #[test]
    fn json_actions_array_carries_reason_per_failed_item() {
        // Mirrors what `emit_summary` hands to `output::emit` in `--json` mode:
        // the raw `actions` vec serialized as-is. A consumer parsing `--json`
        // output must be able to find *why* each failed item failed, not just
        // that it failed.
        let s = Summary::default();
        s.record("upload", "good.bin", true, None);
        s.record("upload", "empty.bin", false, Some("HTTP 402 Payment Required"));
        s.failed.fetch_add(1, Ordering::Relaxed);
        s.transferred.fetch_add(1, Ordering::Relaxed);

        let actions = s.actions.lock().unwrap();
        let failed_entry = actions.iter().find(|a| a["path"] == "empty.bin").unwrap();
        assert_eq!(failed_entry["ok"], false);
        assert_eq!(failed_entry["reason"], "HTTP 402 Payment Required");
        let ok_entry = actions.iter().find(|a| a["path"] == "good.bin").unwrap();
        assert!(ok_entry["reason"].is_null());
    }

    #[test]
    fn failed_lines_formats_action_path_and_reason() {
        let s = Summary::default();
        s.record("upload", "good.bin", true, None);
        s.record("upload", "empty.bin", false, Some("HTTP 402 Payment Required"));
        s.record("download", "other.bin", false, Some("connection reset"));
        let actions = s.actions.lock().unwrap();

        let lines = failed_lines(&actions);
        assert_eq!(lines.len(), 2);
        assert!(lines.contains(&"  upload empty.bin: HTTP 402 Payment Required".to_string()));
        assert!(lines.contains(&"  download other.bin: connection reset".to_string()));
    }

    #[test]
    fn failed_lines_falls_back_when_reason_missing() {
        // Defensive: even if some future call site forgets to pass a reason,
        // the failure is still listed (never silently dropped) with a
        // placeholder rather than an empty/blank line.
        let s = Summary::default();
        s.record("upload", "mystery.bin", false, None);
        let actions = s.actions.lock().unwrap();
        let lines = failed_lines(&actions);
        assert_eq!(lines, vec!["  upload mystery.bin: unknown error".to_string()]);
    }

    #[test]
    fn admit_name_leaves_out_names_that_cannot_be_local_paths() {
        // Names the server accepts (via `create folder ..`, `rename folder` to
        // an absolute path or to `p/q`) but which, joined onto a local root,
        // would escape it. The walk leaves them — and everything under them —
        // out of the inventory and lists them as unsafe instead.
        let mut bad = Vec::new();
        for (name, is_folder) in [("fine.txt", false), ("good", true)] {
            assert!(admit_name("", name, is_folder, &mut bad), "{name}");
        }
        for (name, is_folder) in [("..", false), ("..", true), ("/tmp/pwn", true), ("p/q", true), ("a\\b", true)] {
            assert!(!admit_name("d", name, is_folder, &mut bad), "{name}");
        }
        let got: Vec<(&str, &str, bool)> =
            bad.iter().map(|u| (u.parent.as_str(), u.name.as_str(), u.is_folder)).collect();
        assert_eq!(
            got,
            vec![("d", "..", false), ("d", "..", true), ("d", "/tmp/pwn", true), ("d", "p/q", true), ("d", "a\\b", true)]
        );
    }

    #[test]
    fn shadowed_matches_per_component_not_by_string_prefix() {
        let unsafe_names = vec![
            UnsafeName { parent: String::new(), name: "p/q".into(), is_folder: true, reason: String::new() },
            UnsafeName { parent: "d".into(), name: "a\\b".into(), is_folder: true, reason: String::new() },
        ];
        // A real local `p/q` is two components, not the remote name "p/q".
        assert!(!shadowed(&unsafe_names, "p/q"));
        assert!(!shadowed(&unsafe_names, "p"));
        // A local look-alike of an unsafe name, and anything under it.
        assert!(shadowed(&unsafe_names, "d/a\\b"));
        assert!(shadowed(&unsafe_names, "d/a\\b/inner.txt"));
        assert!(!shadowed(&unsafe_names, "a\\b"));
        assert!(!shadowed(&[], "anything"));
    }

    #[test]
    fn local_names_map_to_the_drive_name_the_upload_stores() {
        // (local name, plainName, type, name the listing then shows, key).
        // Both a local name and the Drive name its upload produces must land
        // on the same key, or `sync up --delete` takes the uploaded copy for
        // remote-only on the next run.
        let table = [
            ("normal.txt", "normal", "txt", "normal.txt", "normal.txt"),
            ("README", "README", "", "README", "README"),
            ("archive.tar.gz", "archive.tar", "gz", "archive.tar.gz", "archive.tar.gz"),
            (".bashrc", ".bashrc", "", ".bashrc", ".bashrc"),
            (".config.json", ".config", "json", ".config.json", ".config.json"),
            ("foo.", "foo", "", "foo", "foo"),
            ("a.", "a", "", "a", "a"),
            ("a..", "a.", "", "a.", "a"),
            ("a..b", "a.", "b", "a..b", "a..b"),
            ("...", "...", "", "...", "..."),
            ("..b", "..b", "", "..b", "..b"),
            (".bashrc.", ".bashrc", "", ".bashrc", ".bashrc"),
            ("foo ", "foo ", "", "foo ", "foo "),
            ("foo. ", "foo", "", "foo", "foo"),
            ("a. b", "a", " b", "a. b", "a. b"),
            ("t.x ", "t", "x ", "t.x ", "t.x "),
            ("sp .txt", "sp ", "txt", "sp .txt", "sp .txt"),
            ("x.txt.", "x.txt", "", "x.txt", "x.txt"),
        ];
        for (local, plain, ftype, shown, key) in table {
            assert_eq!(
                crate::paths::split_file_name(local),
                (plain.to_string(), ftype.to_string()),
                "split of {local:?}"
            );
            assert_eq!(crate::paths::join_file_name(plain, ftype), shown, "join for {local:?}");
            assert_eq!(file_key(local), key, "key of local {local:?}");
            // The uploaded entry, and a local file downloaded from it under
            // the name Drive shows, both meet the original on that key.
            assert_eq!(file_key(shown), key, "key of remote {shown:?}");
            assert_eq!(file_key(key), key, "a key is its own key");
        }
        // Only the last component is a file name; folders are taken verbatim.
        assert_eq!(file_key_rel("d./sub/foo."), "d./sub/foo");
        assert_eq!(file_key_rel("top.txt"), "top.txt");
    }

    fn lf(rel: &str) -> LocalFile {
        LocalFile { rel: rel.to_string(), abs: PathBuf::from(rel), size: 1, mtime: 0 }
    }

    #[test]
    fn key_by_drive_name_reports_local_files_sharing_a_drive_name() {
        let files: HashMap<String, LocalFile> = ["foo", "foo.", "normal.txt", "d/x.txt", "d/x.txt.", "d/y."]
            .iter()
            .map(|r| (r.to_string(), lf(r)))
            .collect();
        let (keyed, collisions) = key_by_drive_name(files);

        let mut keys: Vec<&String> = keyed.keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["d/y", "normal.txt"]);
        assert_eq!(keyed["d/y"].rel, "d/y.");

        let got: Vec<(&str, Vec<&str>, bool)> = collisions
            .iter()
            .map(|c| (c.key.as_str(), c.names.iter().map(String::as_str).collect(), c.remote))
            .collect();
        assert_eq!(
            got,
            vec![("d/x.txt", vec!["d/x.txt", "d/x.txt."], false), ("foo", vec!["foo", "foo."], false)]
        );
        assert!(collisions[1].reason().contains("foo, foo."));
    }

    #[test]
    fn remote_names_sharing_a_key_are_left_out_of_the_inventory() {
        // e.g. `a` uploaded from here next to an `a.` some other client made.
        let remote = |rel: &str| RemoteFile { rel: rel.to_string(), ..rf(1, 0, 0, 0) };
        let (files, collisions) = key_files(
            ["a", "a.", "b.txt", "a..b"].map(remote),
            |rf| rf.rel.as_str(),
            true,
        );
        let mut keys: Vec<&String> = files.keys().collect();
        keys.sort();
        assert_eq!(keys, vec!["a..b", "b.txt"]);
        assert_eq!(collisions.len(), 1);
        assert_eq!(collisions[0].key, "a");
        assert_eq!(collisions[0].names, vec!["a", "a."]);
        assert!(collisions[0].remote);
    }

    fn rf(size: u64, mtime: i64, created: i64, updated: i64) -> RemoteFile {
        RemoteFile {
            rel: "f".into(),
            uuid: "u".into(),
            size,
            mtime,
            file_id: None,
            bucket: String::new(),
            created,
            updated,
        }
    }

    #[test]
    fn uploaded_already_accounts_for_a_replace_keeping_the_old_modification_time() {
        let local = |size, mtime| LocalFile { rel: "f".into(), abs: PathBuf::new(), size, mtime };
        // Fresh entry: judged on modificationTime alone, either direction.
        assert!(uploaded_already(&local(5, 1000), &rf(5, 1000, 2000, 2001)));
        assert!(!uploaded_already(&local(5, 1500), &rf(5, 1000, 2000, 2001)));
        assert!(!uploaded_already(&local(5, 900), &rf(5, 1000, 2000, 2001)));
        assert!(!uploaded_already(&local(6, 1000), &rf(5, 1000, 2000, 2001)));
        // Replaced in place at 5000 (modificationTime still the old 1000):
        // a local edit from before that write is what it uploaded ...
        assert!(uploaded_already(&local(5, 4000), &rf(5, 1000, 2000, 5000)));
        // ... one after it isn't, nor a different size, nor an older file.
        assert!(!uploaded_already(&local(5, 6000), &rf(5, 1000, 2000, 5000)));
        assert!(!uploaded_already(&local(6, 4000), &rf(5, 1000, 2000, 5000)));
        assert!(!uploaded_already(&local(5, 900), &rf(5, 1000, 2000, 5000)));
        // No record timestamps at all: nothing to go on but modificationTime.
        assert!(!uploaded_already(&local(5, 4000), &rf(5, 1000, 0, 0)));
    }

    #[test]
    fn walk_local_skips_partial_downloads() {
        let root = std::env::temp_dir().join(format!("ixr-walk-part-{}", std::process::id()));
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join(".a.txt.inxt-0123456789abcdef.part"), b"x").unwrap();
        std::fs::write(root.join("d/.b.inxt-fedcba9876543210.part"), b"x").unwrap();
        std::fs::write(root.join("d/keep.part"), b"k").unwrap();
        let (mut files, mut dirs) = (HashMap::new(), Vec::new());
        walk_local(&root, &root, "", false, &mut files, &mut dirs);
        let mut got: Vec<_> = files.keys().cloned().collect();
        got.sort();
        assert_eq!(got, ["a.txt", "d/keep.part"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
