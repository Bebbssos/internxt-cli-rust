//! Drive-backed `NFSFileSystem` for the `nfsserve` crate.
//!
//! `nfsserve` owns the NFSv3 wire protocol, mount and portmap; we only implement
//! its storage abstraction over Internxt Drive — the NFS analog of
//! `fuser::Filesystem`. Like FUSE, NFS identifies objects by a stable 64-bit id
//! (`fileid3`), so we keep a two-way inode table (`InodeTable`) interning Drive
//! items lazily on `lookup` / `readdir`. The export root is id 1 (id 0 is
//! reserved).
//!
//! Reads reuse the sequential-streaming reader (forward-skip, backward-seek →
//! ranged download), cached per file id so a run of sequential NFS reads shares
//! one decrypt stream.
//!
//! Writes are the awkward part: NFSv3 has no open/close for data, so there is no
//! `close` on which to finalize an upload. Each written file is buffered to a
//! temp file (existing content materialized lazily) and marked dirty; a
//! background sweeper (`sweep`) uploads the buffer once writes have gone idle,
//! replacing the Drive entry in place, and evicts the buffer once it has been
//! quiet longer still. A final `flush_all` runs on shutdown.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use nfsserve::nfs::{
    fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, nfsstring, sattr3, set_size3,
    specdata3,
};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use rand::RngExt;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, DuplexStream};

use internxt_core::api::DriveApi;
use internxt_core::models::Credentials;
use crate::serve::cache::FolderCache;
use crate::serve::creds::SharedCreds;
use crate::serve::read_stream::{ended_early, StreamFailure, DEAD_STREAM_RESTARTS};
use crate::serve::recent_window::RecentWindow;
use crate::serve::tree::{self, FileItem, FolderItem};

/// Export root id (id 0 is reserved by NFS).
const ROOT_ID: fileid3 = 1;
/// Arbitrary constant filesystem id reported in every `fattr3`.
const FSID: u64 = 0x494e_5854; // "INXT"

/// A dirty write buffer is uploaded once no write has touched it for this long.
const FLUSH_IDLE: std::time::Duration = std::time::Duration::from_secs(2);
/// A clean (already-flushed) write buffer is dropped after this much quiet,
/// releasing its temp file; later reads fall back to the streaming reader.
const EVICT_IDLE: std::time::Duration = std::time::Duration::from_secs(30);
/// A cached read stream unused for this long is dropped (NFS has no close, so
/// otherwise every file ever read keeps its recent-window buffer, pipe and
/// open download connection forever). A later read just restarts a ranged
/// stream at the requested offset.
const READER_IDLE: std::time::Duration = EVICT_IDLE;
/// Cap on cached read streams; past it, the least recently used idle ones go
/// first, so a scan over many files can't pile them up within one idle window.
const MAX_READERS: usize = 32;

/// Delay before the *first* retry after a flush failure. Doubles per
/// additional consecutive failure (see [`retry_backoff`]), so a persistently
/// failing upload (quota exceeded, a file that's too large, a revoked
/// credential, anything non-transient) backs off instead of hammering the
/// Drive API every [`SWEEP_INTERVAL`](super::SWEEP_INTERVAL) tick forever.
const RETRY_BASE: std::time::Duration = std::time::Duration::from_secs(2);
/// Cap on the backoff delay: a long-failing buffer still gets retried at a
/// bounded cadence (never longer than this apart) — it must still eventually
/// succeed once whatever was wrong is fixed (e.g. the user frees up quota),
/// just without the unbounded retry storm.
const RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(60);

/// Delay before retrying a buffer that has failed to flush `fail_count`
/// consecutive times in a row: `0` (no prior failure since the last success)
/// retries as soon as [`FLUSH_IDLE`] allows; otherwise
/// `RETRY_BASE * 2^(fail_count - 1)`, capped at [`RETRY_MAX`]. This only
/// paces *when* the next attempt happens — a dirty buffer is always retried
/// eventually, never given up on.
fn retry_backoff(fail_count: u32) -> std::time::Duration {
    if fail_count == 0 {
        return std::time::Duration::ZERO;
    }
    let shift = fail_count.saturating_sub(1).min(31);
    RETRY_BASE
        .checked_mul(1u32 << shift)
        .map(|d| d.min(RETRY_MAX))
        .unwrap_or(RETRY_MAX)
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Map an internal (anyhow) error to an NFS status. Network/API/IO failures all
/// surface as `NFS3ERR_IO`.
fn to_nfs(e: anyhow::Error) -> nfsstat3 {
    crate::serve::log::warn(&format!("[nfs] error: {e:#}"));
    nfsstat3::NFS3ERR_IO
}

fn fname_to_string(f: &filename3) -> String {
    String::from_utf8_lossy(&f.0).to_string()
}

fn string_to_fname(s: &str) -> filename3 {
    nfsstring(s.as_bytes().to_vec())
}

/// Whether timestamp `a` is strictly before `b` (RFC 3339, any offset/precision;
/// an unparsable one counts as the epoch).
fn is_earlier(a: &str, b: &str) -> bool {
    let t = |s: &str| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.timestamp_nanos_opt().unwrap_or(0)).unwrap_or(0);
    t(a) < t(b)
}

/// RFC3339 → `nfstime3`. Falls back to the epoch on parse failure.
fn rfc3339_to_nfstime(s: &str) -> nfstime3 {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| nfstime3 {
            seconds: dt.timestamp().clamp(0, u32::MAX as i64) as u32,
            nseconds: dt.timestamp_subsec_nanos(),
        })
        .unwrap_or(nfstime3 { seconds: 0, nseconds: 0 })
}

/// Split a filename into (plainName, extension-without-dot). Mirrors the other
/// backends: a leading-dot name like `.env` has no extension.
fn split_name(name: &str) -> (String, String) {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    if stem.is_empty() {
        (name.to_string(), String::new())
    } else {
        (stem.to_string(), ext.to_string())
    }
}

fn temp_path(dir: Option<&Path>) -> PathBuf {
    let mut rnd = [0u8; 16];
    rand::rng().fill(&mut rnd);
    let base = dir.map(|d| d.to_path_buf()).unwrap_or_else(std::env::temp_dir);
    base.join(format!("internxt-nfs-{}.tmp", hex::encode(rnd)))
}

#[derive(Clone, Copy, PartialEq)]
enum NodeKind {
    Dir,
    File,
}

/// Everything we remember about one interned inode.
#[derive(Clone)]
struct NodeData {
    uuid: String,
    parent: fileid3,
    parent_uuid: String,
    name: String,
    kind: NodeKind,
    size: u64,
    bucket: String,
    file_id: Option<String>,
    file_type: String,
    plain_name: String,
    updated_at: String,
}

#[derive(Default)]
struct InodeTable {
    map: HashMap<fileid3, NodeData>,
    by_parent_name: HashMap<(fileid3, String), fileid3>,
    /// Files not on Drive yet (empty uuid), so `pending_children` needn't
    /// scan the whole table on every readdir.
    pending: std::collections::HashSet<fileid3>,
    next_id: fileid3,
}

impl InodeTable {
    fn track_pending(&mut self, id: fileid3) {
        match self.map.get(&id) {
            Some(nd) if nd.kind == NodeKind::File && nd.uuid.is_empty() => {
                self.pending.insert(id);
            }
            _ => {
                self.pending.remove(&id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Read handle: sequential streaming reader (ported from the SMB/FUSE backends)
// ---------------------------------------------------------------------------

/// Forward gaps up to this size are skipped by reading-and-discarding from the
/// live stream; past it, the stream restarts as a ranged download instead —
/// see the matching constant in `fuse/fs.rs` for why this matters for MP4
/// playback (moov-atom-at-end probing jumps).
const MAX_FORWARD_SKIP: u64 = 8 * 1024 * 1024;

struct ReadStream {
    reader: DuplexStream,
    pos: u64,
    task: tokio::task::JoinHandle<()>,
    /// Set by the producer if its download failed (the pipe then closes
    /// short of the file's end).
    failed: StreamFailure,
}
impl Drop for ReadStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read-only file body, cached per file id: lazily (re)starts a decrypt stream
/// and serves reads from it. Forward gaps up to [`MAX_FORWARD_SKIP`] skip
/// in-stream; a backward read, or a forward gap past the threshold, restarts
/// as a ranged download of only the covering shards.
struct ReadState {
    file_id: String,
    bucket: String,
    mnemonic: String,
    net_user: String,
    net_pass: String,
    size: u64,
    stream: tokio::sync::Mutex<Option<ReadStream>>,
    recent: tokio::sync::Mutex<RecentWindow>,
    /// Last time a read used this stream; drives eviction in `sweep`.
    last_used: Mutex<Instant>,
}

/// Which cached readers to drop at `now`: every one idle for at least
/// [`READER_IDLE`], then — if more than `max` would remain — the least
/// recently used of the rest. A reader with a read in flight (someone else
/// holds its `Arc`) is never chosen.
fn readers_to_evict(readers: &HashMap<fileid3, Arc<ReadState>>, now: Instant, max: usize) -> Vec<fileid3> {
    let mut keep: Vec<(Instant, fileid3)> = Vec::new();
    let mut evict = Vec::new();
    let mut busy = 0;
    for (id, rs) in readers {
        if Arc::strong_count(rs) > 1 {
            busy += 1;
            continue;
        }
        let used = *rs.last_used.lock().unwrap();
        if now.duration_since(used) >= READER_IDLE {
            evict.push(*id);
        } else {
            keep.push((used, *id));
        }
    }
    let excess = (keep.len() + busy).saturating_sub(max);
    if excess > 0 {
        keep.sort();
        evict.extend(keep.iter().take(excess).map(|(_, id)| *id));
    }
    evict
}

impl ReadState {
    fn touch(&self) {
        *self.last_used.lock().unwrap() = Instant::now();
    }

    fn start_stream(&self, start: u64) -> ReadStream {
        let (mut writer, reader) = tokio::io::duplex(256 * 1024);
        let net = crate::net_client::network_api(&self.net_user, &self.net_pass);
        let mnemonic = self.mnemonic.clone();
        let bucket = self.bucket.clone();
        let file_id = self.file_id.clone();
        let size = self.size;
        let failed = StreamFailure::default();
        let failed_tx = failed.clone();
        let task = tokio::spawn(async move {
            let range = if start == 0 {
                None
            } else {
                Some((start, size.saturating_sub(start)))
            };
            if let Err(e) = internxt_core::transfer::download_file_to_writer(
                &net, &mnemonic, &bucket, &file_id, &mut writer, range,
            )
            .await
            {
                crate::serve::log::warn(&format!("[nfs] read stream error: {e:#}"));
                let _ = failed_tx.set(format!("{e:#}"));
            }
            let _ = writer.shutdown().await;
        });
        ReadStream { reader, pos: start, task, failed }
    }

    async fn read_at(&self, offset: u64, len: usize) -> anyhow::Result<Vec<u8>> {
        self.read_at_with(offset, len, |start| self.start_stream(start)).await
    }

    /// [`Self::read_at`] with the stream starter injected, so tests can feed
    /// it streams that die mid-file without touching the network.
    async fn read_at_with(
        &self,
        offset: u64,
        len: usize,
        start_stream: impl Fn(u64) -> ReadStream,
    ) -> anyhow::Result<Vec<u8>> {
        if self.file_id.is_empty() || offset >= self.size {
            return Ok(Vec::new());
        }
        // Fast path: fully served from recently-streamed bytes, whether or
        // not the live stream has since moved on — no network touched, no
        // stream restart, regardless of which way `offset` moved.
        if let Some(buf) = self.recent.lock().await.read_full(offset, len) {
            return Ok(buf);
        }

        let mut guard = self.stream.lock().await;
        let cap = (self.size - offset).min(len as u64) as usize;
        let mut buf = vec![0u8; cap];
        let mut filled = 0;
        let mut restarts = 0;
        loop {
            // Next byte wanted: `offset`, or past what an earlier (dead)
            // stream already delivered for this read.
            let at = offset + filled as u64;
            let restart = match &*guard {
                Some(s) => at < s.pos || at - s.pos > MAX_FORWARD_SKIP,
                None => true,
            };
            if restart {
                *guard = Some(start_stream(at));
            }
            let stream = guard.as_mut().unwrap();

            // Forward gap: discard bytes already downloaded to reach `at`,
            // but still remember them — a re-read of this exact gap a moment
            // later (common while parsing a container index) then hits the
            // fast path above instead of forcing yet another restart.
            if at > stream.pos {
                let mut to_skip = at - stream.pos;
                let mut scratch = [0u8; 64 * 1024];
                while to_skip > 0 {
                    let want = (to_skip as usize).min(scratch.len());
                    let n = stream.reader.read(&mut scratch[..want]).await?;
                    if n == 0 {
                        break;
                    }
                    self.recent.lock().await.push(&scratch[..n], stream.pos);
                    to_skip -= n as u64;
                    stream.pos += n as u64;
                }
            }

            if stream.pos == at {
                while filled < cap {
                    let n = stream.reader.read(&mut buf[filled..]).await?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                    stream.pos += n as u64;
                }
            }
            if filled == cap {
                break;
            }

            // The pipe closed short of `size`: the download died mid-file.
            // Never pass that off as EOF (a short/empty read below `size`
            // reads as a truncated file, and a dead stream left cached here
            // would answer 0 bytes at this offset forever) — drop it, restart
            // once from where it stopped, then fail the read.
            let why = ended_early(stream.pos, self.size, &stream.failed);
            *guard = None;
            if restarts == DEAD_STREAM_RESTARTS {
                anyhow::bail!(why);
            }
            restarts += 1;
            crate::serve::log::warn(&format!("[nfs] {why}; restarting"));
        }
        self.recent.lock().await.push(&buf, offset);
        self.touch();
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// Write buffer: temp-file whole-file model with idle upload (no NFS close)
// ---------------------------------------------------------------------------

struct WriteBuffer {
    fileid: fileid3,
    temp_path: PathBuf,
    file: tokio::sync::Mutex<tokio::fs::File>,
    materialized: tokio::sync::Mutex<bool>,
    /// One flush at a time per buffer.
    flush_lock: tokio::sync::Mutex<()>,
    dirty: AtomicBool,
    size: AtomicU64,
    /// Bumped every time `write_at`/`setattr` mutates the temp file, always
    /// under the `file` lock alongside the mutation it accompanies. A flush
    /// snapshots this before uploading and compares it after: if it moved, a
    /// write landed while the (path-based, out-of-band) upload was reading the
    /// file, so the just-uploaded bytes may be stale or torn and `dirty` must
    /// NOT be cleared — see `clear_dirty_if_unchanged`.
    write_gen: AtomicU64,
    last_write: Mutex<Instant>,
    /// Consecutive flush failures since the last success (or since creation).
    /// Reset to 0 on a successful flush; drives [`retry_backoff`] so a
    /// persistently-failing buffer is retried with growing gaps instead of
    /// every sweep tick — see `sweep`'s dirty branch.
    fail_count: AtomicU32,
    /// When the most recent flush *attempt* (successful or not) started.
    /// Compared against `retry_backoff(fail_count)` in `sweep` to decide
    /// whether enough time has passed to retry.
    last_attempt: Mutex<Instant>,
    /// Existing Drive entry to replace in place (uuid stays, fileId+size swap).
    /// `None` = a not-yet-created file: the first flush creates the entry (with
    /// content) and stores its uuid here, so later flushes replace. Deferring the
    /// create avoids a 0-byte `createFileEntry`, which free/legacy plans reject
    /// (HTTP 402 "You can not have empty files").
    existing_uuid: Mutex<Option<String>>,
    // The create path's target (name, folder) is read from the node at
    // flush time — a rename moves the node, not this buffer.
    bucket: String,
    mnemonic: String,
    net_user: String,
    net_pass: String,
    base_file_id: Option<String>,
    base_bucket: String,
    base_size: u64,
}

impl WriteBuffer {
    async fn ensure_materialized(&self) -> anyhow::Result<()> {
        let mut done = self.materialized.lock().await;
        if *done {
            return Ok(());
        }
        if let Some(fid) = &self.base_file_id {
            if self.base_size > 0 {
                let net = crate::net_client::network_api(&self.net_user, &self.net_pass);
                let mut f = self.file.lock().await;
                f.seek(std::io::SeekFrom::Start(0)).await?;
                internxt_core::transfer::download_file_to_writer(
                    &net,
                    &self.mnemonic,
                    &self.base_bucket,
                    fid,
                    &mut *f,
                    None,
                )
                .await?;
                f.flush().await?;
                self.size.store(self.base_size, Ordering::SeqCst);
            }
        }
        *done = true;
        Ok(())
    }

    async fn write_at(&self, offset: u64, data: &[u8]) -> anyhow::Result<()> {
        self.ensure_materialized().await?;
        {
            let mut f = self.file.lock().await;
            f.seek(std::io::SeekFrom::Start(offset)).await?;
            f.write_all(data).await?;
            // Bump size/gen while still holding the file lock so a concurrent
            // flush that takes this same lock (see `flush_writer`) observes a
            // consistent (bytes, size, gen) snapshot — never a gen that has
            // already moved past a size/byte update it hasn't seen yet.
            self.size.fetch_max(offset + data.len() as u64, Ordering::SeqCst);
            self.write_gen.fetch_add(1, Ordering::SeqCst);
        }
        self.dirty.store(true, Ordering::SeqCst);
        *self.last_write.lock().unwrap() = Instant::now();
        Ok(())
    }

    /// True if no write has landed since `gen_before` (a snapshot taken by
    /// `flush_writer` before it started the out-of-band upload read). Only in
    /// that case is it safe to clear `dirty` — otherwise a write happened
    /// while the upload was reading the file, the just-uploaded bytes may be
    /// stale/torn, and `dirty` must stay set so the next sweep re-flushes.
    fn clear_dirty_if_unchanged(&self, gen_before: u64) -> bool {
        if self.write_gen.load(Ordering::SeqCst) == gen_before {
            self.dirty.store(false, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Record a failed flush attempt: bumps the consecutive-failure count and
    /// stamps the attempt time, so `sweep` backs off before retrying (see
    /// [`retry_backoff`]). Called on every `flush_writer` error path that
    /// leaves `dirty` set.
    fn record_flush_failure(&self) {
        self.fail_count.fetch_add(1, Ordering::SeqCst);
        *self.last_attempt.lock().unwrap() = Instant::now();
    }

    /// Record a successful flush: clears the failure count so a later failure
    /// (e.g. after the buffer is written to again) starts backing off from
    /// scratch rather than compounding on old failures.
    fn record_flush_success(&self) {
        self.fail_count.store(0, Ordering::SeqCst);
        *self.last_attempt.lock().unwrap() = Instant::now();
    }

    /// Record a failed flush attempt and log it, including the running
    /// failure count and the backoff before the next retry — so an operator
    /// watching the logs can see the retry pacing (e.g. "next retry in 32s")
    /// instead of a wall of identical one-second-apart lines.
    fn log_flush_failure(&self, msg: &str) {
        self.record_flush_failure();
        let fail_count = self.fail_count.load(Ordering::SeqCst);
        let backoff = retry_backoff(fail_count);
        crate::serve::log::warn(&format!(
            "{msg} (fileid={}, consecutive failures={fail_count}, next retry in {}s)",
            self.fileid,
            backoff.as_secs()
        ));
    }

    async fn read_at(&self, offset: u64, len: usize) -> anyhow::Result<Vec<u8>> {
        self.ensure_materialized().await?;
        let size = self.size.load(Ordering::SeqCst);
        if offset >= size {
            return Ok(Vec::new());
        }
        let mut f = self.file.lock().await;
        f.seek(std::io::SeekFrom::Start(offset)).await?;
        let cap = (size - offset).min(len as u64) as usize;
        let mut buf = vec![0u8; cap];
        let mut filled = 0;
        while filled < cap {
            let n = f.read(&mut buf[filled..]).await?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        Ok(buf)
    }
}

impl Drop for WriteBuffer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temp_path);
    }
}

// ---------------------------------------------------------------------------
// Shared backend state
// ---------------------------------------------------------------------------

pub struct Inner {
    shared: Arc<SharedCreds>,
    cache: Arc<FolderCache>,
    delete_permanently: bool,
    read_only: bool,
    spool_dir: Option<PathBuf>,
    upload_sem: Option<Arc<tokio::sync::Semaphore>>,
    upload_limit: crate::upload_limit::UploadLimit,
    recent_window: u64,
    inodes: Mutex<InodeTable>,
    readers: Mutex<HashMap<fileid3, Arc<ReadState>>>,
    writers: Mutex<HashMap<fileid3, Arc<WriteBuffer>>>,
}

impl Inner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        shared: Arc<SharedCreds>,
        cache: Arc<FolderCache>,
        root_folder: String,
        root_updated_at: String,
        delete_permanently: bool,
        read_only: bool,
        spool_dir: Option<PathBuf>,
        upload_sem: Option<Arc<tokio::sync::Semaphore>>,
        upload_limit: crate::upload_limit::UploadLimit,
        recent_window: u64,
    ) -> Self {
        let mut table = InodeTable {
            next_id: 2,
            ..Default::default()
        };
        table.map.insert(
            ROOT_ID,
            NodeData {
                uuid: root_folder.clone(),
                parent: ROOT_ID,
                parent_uuid: root_folder,
                name: String::new(),
                kind: NodeKind::Dir,
                size: 0,
                bucket: String::new(),
                file_id: None,
                file_type: String::new(),
                plain_name: String::new(),
                updated_at: root_updated_at,
            },
        );
        Inner {
            shared,
            cache,
            delete_permanently,
            read_only,
            spool_dir,
            upload_sem,
            upload_limit,
            recent_window,
            inodes: Mutex::new(table),
            readers: Mutex::new(HashMap::new()),
            writers: Mutex::new(HashMap::new()),
        }
    }

    fn creds(&self) -> Arc<Credentials> {
        self.shared.get()
    }

    async fn acquire_upload(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        match &self.upload_sem {
            Some(s) => s.clone().acquire_owned().await.ok(),
            None => None,
        }
    }

    fn node(&self, id: fileid3) -> Option<NodeData> {
        self.inodes.lock().unwrap().map.get(&id).cloned()
    }

    fn writer(&self, id: fileid3) -> Option<Arc<WriteBuffer>> {
        self.writers.lock().unwrap().get(&id).cloned()
    }

    /// Intern (or refresh) a child under `parent`, returning its stable id.
    fn intern(&self, parent: fileid3, mut nd: NodeData) -> fileid3 {
        nd.parent = parent;
        let mut t = self.inodes.lock().unwrap();
        let key = (parent, nd.name.clone());
        if let Some(&id) = t.by_parent_name.get(&key) {
            if let Some(existing) = t.map.get_mut(&id) {
                existing.uuid = nd.uuid;
                existing.kind = nd.kind;
                existing.size = nd.size;
                existing.bucket = nd.bucket;
                existing.file_id = nd.file_id;
                existing.file_type = nd.file_type;
                existing.plain_name = nd.plain_name;
                // A directory's mtime is bumped locally on every child change
                // (`touch_dir`); a listing's older `updatedAt` must not undo it.
                if !(nd.kind == NodeKind::Dir && is_earlier(&nd.updated_at, &existing.updated_at)) {
                    existing.updated_at = nd.updated_at;
                }
                existing.parent_uuid = nd.parent_uuid;
            }
            t.track_pending(id);
            return id;
        }
        let id = t.next_id;
        t.next_id += 1;
        t.map.insert(id, nd);
        t.by_parent_name.insert(key, id);
        t.track_pending(id);
        id
    }

    /// Bump a directory's mtime after one of its children changed. The NFS
    /// client caches a directory's listing for as long as its attributes stay
    /// the same, so without this a new/removed/renamed child stays invisible
    /// to `ls` on the mount.
    fn touch_dir(&self, id: fileid3) {
        if let Some(nd) = self.inodes.lock().unwrap().map.get_mut(&id) {
            let now = now_rfc3339();
            if is_earlier(&nd.updated_at, &now) {
                nd.updated_at = now;
            }
        }
    }

    /// A file interned under `dir` that isn't on Drive yet: created over NFS,
    /// its entry is only made by the first flush (see `create`). Drive
    /// lookups can't see it, so lookup/readdir/remove/rename check here first.
    fn pending_child(&self, dir: fileid3, name: &str) -> Option<(fileid3, NodeData)> {
        let t = self.inodes.lock().unwrap();
        let id = *t.by_parent_name.get(&(dir, name.to_string()))?;
        let nd = t.map.get(&id)?;
        (nd.kind == NodeKind::File && nd.uuid.is_empty()).then(|| (id, nd.clone()))
    }

    /// Every not-yet-flushed file under `dir` (see `pending_child`).
    fn pending_children(&self, dir: fileid3) -> Vec<(fileid3, NodeData)> {
        let t = self.inodes.lock().unwrap();
        t.pending
            .iter()
            .filter_map(|id| t.map.get(id).map(|nd| (*id, nd)))
            .filter(|(_, nd)| nd.parent == dir && nd.kind == NodeKind::File && nd.uuid.is_empty())
            .map(|(id, nd)| (id, nd.clone()))
            .collect()
    }

    /// After a rename: the node keeps its file id (the client goes on using
    /// that handle under the new name) and moves to `new_name` under
    /// `new_parent`; any node that was there (a replaced target) is dropped.
    fn move_node(&self, old_parent: fileid3, old_name: &str, new_parent: fileid3, new_parent_uuid: &str, new_name: &str) {
        if old_parent == new_parent && old_name == new_name {
            return;
        }
        let replaced = self
            .inodes
            .lock()
            .unwrap()
            .by_parent_name
            .get(&(new_parent, new_name.to_string()))
            .copied();
        if let Some(r) = replaced {
            self.remove_node(r);
        }
        let mut t = self.inodes.lock().unwrap();
        let Some(id) = t.by_parent_name.remove(&(old_parent, old_name.to_string())) else {
            return;
        };
        if let Some(nd) = t.map.get_mut(&id) {
            nd.parent = new_parent;
            nd.parent_uuid = new_parent_uuid.to_string();
            nd.name = new_name.to_string();
            if nd.kind == NodeKind::File {
                let (plain, ftype) = split_name(new_name);
                nd.plain_name = plain;
                nd.file_type = ftype;
            } else {
                nd.plain_name = new_name.to_string();
            }
        }
        t.by_parent_name.insert((new_parent, new_name.to_string()), id);
        t.track_pending(id);
    }

    fn remove_node(&self, id: fileid3) {
        let mut t = self.inodes.lock().unwrap();
        if let Some(nd) = t.map.remove(&id) {
            t.by_parent_name.remove(&(nd.parent, nd.name));
        }
        t.pending.remove(&id);
        drop(t);
        self.readers.lock().unwrap().remove(&id);
        self.writers.lock().unwrap().remove(&id);
    }

    fn set_node_size(&self, id: fileid3, size: u64) {
        if let Some(nd) = self.inodes.lock().unwrap().map.get_mut(&id) {
            nd.size = size;
        }
    }

    /// Set a node's Drive uuid (after its entry is created on first flush).
    fn set_node_uuid(&self, id: fileid3, uuid: &str) {
        let mut t = self.inodes.lock().unwrap();
        if let Some(nd) = t.map.get_mut(&id) {
            nd.uuid = uuid.to_string();
        }
        t.track_pending(id);
    }

    /// Update a file node after a flush (new fileId + size).
    fn update_file_node(&self, id: fileid3, file_id: String, size: u64, bucket: String) {
        if let Some(nd) = self.inodes.lock().unwrap().map.get_mut(&id) {
            nd.file_id = if file_id.is_empty() { None } else { Some(file_id) };
            nd.size = size;
            nd.bucket = bucket;
            nd.updated_at = now_rfc3339();
        }
    }

    fn node_from_folder(&self, parent: fileid3, parent_uuid: &str, f: &FolderItem) -> NodeData {
        NodeData {
            uuid: f.uuid.clone(),
            parent,
            parent_uuid: parent_uuid.to_string(),
            name: f.plain_name.clone(),
            kind: NodeKind::Dir,
            size: 0,
            bucket: String::new(),
            file_id: None,
            file_type: String::new(),
            plain_name: f.plain_name.clone(),
            updated_at: f.updated_at.clone(),
        }
    }

    fn node_from_file(&self, parent: fileid3, parent_uuid: &str, f: &FileItem) -> NodeData {
        NodeData {
            uuid: f.uuid.clone(),
            parent,
            parent_uuid: parent_uuid.to_string(),
            name: f.display_name(),
            kind: NodeKind::File,
            size: f.size,
            bucket: f.bucket.clone(),
            file_id: f.file_id.clone(),
            file_type: f.file_type.clone(),
            plain_name: f.plain_name.clone(),
            updated_at: f.updated_at.clone(),
        }
    }

    fn make_fattr(&self, id: fileid3, kind: NodeKind, size: u64, updated_at: &str) -> fattr3 {
        let t = rfc3339_to_nfstime(updated_at);
        let (ftype, mode, nlink) = match kind {
            NodeKind::Dir => (ftype3::NF3DIR, 0o777, 2),
            NodeKind::File => (ftype3::NF3REG, 0o666, 1),
        };
        fattr3 {
            ftype,
            mode,
            nlink,
            uid: 0,
            gid: 0,
            size,
            used: size,
            rdev: specdata3 { specdata1: 0, specdata2: 0 },
            fsid: FSID,
            fileid: id,
            atime: t,
            mtime: t,
            ctime: t,
        }
    }

    /// The effective size of a node (buffered size if a write buffer exists).
    fn effective_size(&self, id: fileid3, node: &NodeData) -> u64 {
        self.writer(id)
            .map(|wb| wb.size.load(Ordering::SeqCst))
            .unwrap_or(node.size)
    }

    /// Cached streaming reader for a file id (built from `node` on first use).
    fn reader_for(&self, id: fileid3, node: &NodeData) -> Arc<ReadState> {
        if let Some(rs) = self.readers.lock().unwrap().get(&id) {
            rs.touch();
            return rs.clone();
        }
        let creds = self.creds();
        let bucket = if node.bucket.is_empty() {
            creds.bucket().to_string()
        } else {
            node.bucket.clone()
        };
        let rs = Arc::new(ReadState {
            file_id: node.file_id.clone().unwrap_or_default(),
            bucket,
            mnemonic: creds.mnemonic().to_string(),
            net_user: creds.net_user().to_string(),
            net_pass: creds.net_pass().to_string(),
            size: node.size,
            stream: tokio::sync::Mutex::new(None),
            recent: tokio::sync::Mutex::new(RecentWindow::new(self.recent_window)),
            last_used: Mutex::new(Instant::now()),
        });
        let rs = self.readers.lock().unwrap().entry(id).or_insert(rs).clone();
        // Hold `rs` while trimming so the one just handed out counts as busy.
        self.evict_readers(MAX_READERS);
        rs
    }

    /// Drop idle cached readers (and the oldest ones past `max`). Dropping
    /// the last `Arc` aborts the reader's download task, releasing its
    /// connection; the values are dropped outside the map lock.
    fn evict_readers(&self, max: usize) {
        let dropped: Vec<Arc<ReadState>> = {
            let mut readers = self.readers.lock().unwrap();
            readers_to_evict(&readers, Instant::now(), max)
                .into_iter()
                .filter_map(|id| readers.remove(&id))
                .collect()
        };
        drop(dropped);
    }

    /// Get (or lazily create) the write buffer for a file id.
    async fn writer_for(&self, id: fileid3, node: &NodeData) -> Result<Arc<WriteBuffer>, nfsstat3> {
        if let Some(wb) = self.writer(id) {
            return Ok(wb);
        }
        let creds = self.creds();
        let temp = temp_path(self.spool_dir.as_deref());
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .await
            .map_err(|_| nfsstat3::NFS3ERR_IO)?;
        let base_bucket = if node.bucket.is_empty() {
            creds.bucket().to_string()
        } else {
            node.bucket.clone()
        };
        let existing_uuid = if node.uuid.is_empty() {
            None
        } else {
            Some(node.uuid.clone())
        };
        let wb = Arc::new(WriteBuffer {
            fileid: id,
            temp_path: temp,
            file: tokio::sync::Mutex::new(file),
            materialized: tokio::sync::Mutex::new(false),
            flush_lock: tokio::sync::Mutex::new(()),
            dirty: AtomicBool::new(false),
            size: AtomicU64::new(node.size),
            write_gen: AtomicU64::new(0),
            last_write: Mutex::new(Instant::now()),
            fail_count: AtomicU32::new(0),
            last_attempt: Mutex::new(Instant::now()),
            existing_uuid: Mutex::new(existing_uuid),
            bucket: creds.bucket().to_string(),
            mnemonic: creds.mnemonic().to_string(),
            net_user: creds.net_user().to_string(),
            net_pass: creds.net_pass().to_string(),
            base_file_id: node.file_id.clone(),
            base_bucket,
            base_size: node.size,
        });
        Ok(self.writers.lock().unwrap().entry(id).or_insert(wb).clone())
    }

    /// Upload a dirty buffer and replace the Drive entry in place. Best-effort:
    /// on error the buffer stays dirty and is retried on the next sweep.
    async fn flush_writer(&self, wb: Arc<WriteBuffer>) {
        let _g = wb.flush_lock.lock().await;
        if !wb.dirty.load(Ordering::SeqCst) {
            return;
        }
        // Snapshot (gen, size) together, under the same lock `write_at` holds
        // while it mutates the file, so this pairing is consistent with the
        // bytes on disk at this instant. The upload below reads the temp file
        // by path through a separate handle (not this lock) — `gen_before` is
        // how we detect if a write raced that out-of-band read.
        let (gen_before, size) = {
            let mut f = wb.file.lock().await;
            if let Err(e) = f.flush().await {
                wb.log_flush_failure(&format!("[nfs] flush temp failed: {e}"));
                return;
            }
            (wb.write_gen.load(Ordering::SeqCst), wb.size.load(Ordering::SeqCst))
        };
        let existing = wb.existing_uuid.lock().unwrap().clone();
        // Upload target = where the file is *now*: a rename since this buffer
        // was made moved the node, not the buffer. A file removed since (its
        // node is gone) must not be written back at all.
        if self.node(wb.fileid).is_none() {
            wb.dirty.store(false, Ordering::SeqCst);
            return;
        }
        // A not-yet-created file with no content: don't call createFileEntry with
        // a 0-byte body (free/legacy plans reject empty files with HTTP 402). Stop
        // retrying; if it's later written, `dirty` flips back on and it uploads.
        // Not a failure (nothing was attempted), so clear any stale backoff too.
        if size == 0 && existing.is_none() {
            wb.clear_dirty_if_unchanged(gen_before);
            wb.fail_count.store(0, Ordering::SeqCst);
            return;
        }
        if let Err(e) = self.upload_limit.check(size) {
            crate::serve::log::warn(&format!("[nfs] upload rejected: {e:#}"));
            // Too big to ever upload; drop the dirty flag so we stop retrying.
            // Not a transient failure, so clear the backoff state too — a
            // later write that shrinks the file back under the limit should
            // get an immediate first attempt, not an inherited backoff.
            wb.dirty.store(false, Ordering::SeqCst);
            wb.fail_count.store(0, Ordering::SeqCst);
            return;
        }
        let creds = self.creds();
        let token = &creds.token;
        let api = DriveApi::for_credentials(&creds);
        let net = crate::net_client::network_api(&wb.net_user, &wb.net_pass);

        let _permit = self.acquire_upload().await;
        let file_id = if size == 0 {
            String::new()
        } else {
            match internxt_core::transfer::upload_file_to_network(
                &net,
                &wb.bucket,
                &wb.mnemonic,
                &wb.temp_path,
                size,
                None,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    wb.log_flush_failure(&format!("[nfs] upload failed: {e:#}"));
                    return;
                }
            }
        };
        // Re-read the target now that the (possibly long) upload is done: a
        // rename since moved the node, an unlink removed it.
        let Some(target) = self.node(wb.fileid) else {
            wb.dirty.store(false, Ordering::SeqCst);
            return;
        };
        let (plain, ftype, parent_uuid) = (target.plain_name, target.file_type, target.parent_uuid);
        let now = now_rfc3339();
        let file_uuid = match existing {
            // Replace an existing Drive entry in place (keeps uuid/name/folder),
            // except when truncating to zero bytes — see the uuid note below.
            Some(uuid) => {
                let replaced = match api
                    .replace_file_or_recreate(
                        token,
                        &uuid,
                        &file_id,
                        size,
                        &plain,
                        &ftype,
                        &parent_uuid,
                        &wb.bucket,
                        &now,
                        &now,
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(e) if size == 0 && internxt_core::api::api_status(&e) == Some(402) => {
                        // The plan refuses empty files (free/legacy plans):
                        // retrying can't help, so stop — unless a write came
                        // in meanwhile, which gives it content to upload.
                        wb.clear_dirty_if_unchanged(gen_before);
                        crate::serve::log::warn(&format!("[nfs] replace refused by the plan, giving up: {e:#}"));
                        return;
                    }
                    Err(e) => {
                        wb.log_flush_failure(&format!("[nfs] replace failed: {e:#}"));
                        return;
                    }
                };
                // Truncating to zero bytes can't go through PUT /files/{uuid}
                // (the API 500s on an empty fileId), so core falls back to
                // trash-then-create, which mints a new uuid. Adopt it here —
                // unlike the other backends this one keeps `existing_uuid`
                // across flushes, so a stale uuid would make the next flush
                // replace a trashed entry.
                if replaced.uuid != uuid {
                    *wb.existing_uuid.lock().unwrap() = Some(replaced.uuid.clone());
                    self.set_node_uuid(wb.fileid, &replaced.uuid);
                    self.cache.record_gone(&uuid);
                }
                // Cached (or lagging) listing would otherwise keep serving the
                // old size.
                self.cache.record_file(
                    &parent_uuid,
                    tree::FileItem::written(&replaced.uuid, &plain, &ftype, size, &file_id, &wb.bucket, &now),
                );
                replaced.uuid
            }
            // First flush of a new file: create the entry now (with content), then
            // remember its uuid so subsequent flushes replace instead of re-create.
            None => match api
                .create_file_entry(
                    token,
                    &plain,
                    &ftype,
                    size,
                    &parent_uuid,
                    &file_id,
                    &wb.bucket,
                    &now,
                    &now,
                )
                .await
            {
                Ok(created) => {
                    *wb.existing_uuid.lock().unwrap() = Some(created.uuid.clone());
                    self.set_node_uuid(wb.fileid, &created.uuid);
                    if let Some(parent) = self.node(wb.fileid).map(|n| n.parent) {
                        self.touch_dir(parent);
                    }
                    self.cache.record_file(
                        &parent_uuid,
                        tree::FileItem::written(&created.uuid, &plain, &ftype, size, &file_id, &wb.bucket, &now),
                    );
                    created.uuid
                }
                Err(e) => {
                    wb.log_flush_failure(&format!("[nfs] createFileEntry failed: {e:#}"));
                    return;
                }
            },
        };

        crate::serve::thumbnail::upload_thumbnail_best_effort(
            &net, &api, token, &wb.bucket, &wb.mnemonic, &file_uuid, &ftype, &wb.temp_path,
            size, "nfs",
        )
        .await;
        // Bookkeeping (uuid/file_id/size on the Drive-side node) is always kept
        // in sync with what was actually uploaded, even if a write raced the
        // upload — the entry really was created/replaced with these values.
        // But `dirty` is only cleared if nothing wrote to the buffer while the
        // upload was reading it; otherwise clearing it here would silently
        // drop the racing write (it set `dirty = true` but this unconditional
        // clear used to stomp it right back to `false`, and the buffer's
        // eventual eviction discarded the never-uploaded bytes for good).
        // Leaving `dirty = true` means the next sweep re-flushes with the
        // buffer's current (post-race) content.
        let cleared = wb.clear_dirty_if_unchanged(gen_before);
        // The upload itself succeeded (bytes landed on Drive) regardless of
        // whether a race left `dirty` set again — reset the failure streak so
        // a future failure starts backing off from scratch.
        wb.record_flush_success();
        self.update_file_node(wb.fileid, file_id, size, wb.bucket.clone());
        self.readers.lock().unwrap().remove(&wb.fileid);
        if cleared {
            crate::serve::log::trace(&format!(
                "[nfs] [UPLOAD] fileid={} ({size} bytes) done",
                wb.fileid
            ));
        } else {
            crate::serve::log::trace(&format!(
                "[nfs] [UPLOAD] fileid={} ({size} bytes) done, but written to \
                 again during upload; re-flushing on next sweep",
                wb.fileid
            ));
        }
    }

    /// One sweep: flush idle-dirty buffers, evict long-quiet clean ones and
    /// idle read streams.
    pub async fn sweep(&self) {
        self.evict_readers(MAX_READERS);
        let snapshot: Vec<(fileid3, Arc<WriteBuffer>)> = self
            .writers
            .lock()
            .unwrap()
            .iter()
            .map(|(id, wb)| (*id, wb.clone()))
            .collect();
        let now = Instant::now();
        for (id, wb) in snapshot {
            let idle = now.duration_since(*wb.last_write.lock().unwrap());
            if wb.dirty.load(Ordering::SeqCst) {
                if idle < FLUSH_IDLE {
                    continue;
                }
                // Beyond the idle threshold, a buffer with no failure history
                // is flushed on this tick as before. One that has been
                // failing repeatedly (quota exceeded, revoked credential,
                // ...) is only retried once its backoff has elapsed, so a
                // permanently-failing upload backs off instead of hitting the
                // Drive API (and the log) every SWEEP_INTERVAL tick forever —
                // it is still retried, just less often the longer it fails.
                let fail_count = wb.fail_count.load(Ordering::SeqCst);
                if fail_count > 0 {
                    let since_attempt = now.duration_since(*wb.last_attempt.lock().unwrap());
                    if since_attempt < retry_backoff(fail_count) {
                        continue;
                    }
                }
                self.flush_writer(wb).await;
            } else if idle >= EVICT_IDLE {
                self.writers.lock().unwrap().remove(&id);
            }
        }
    }

    /// Flush every dirty buffer (called on shutdown).
    pub async fn flush_all(&self) {
        let snapshot: Vec<Arc<WriteBuffer>> = self
            .writers
            .lock()
            .unwrap()
            .values()
            .filter(|wb| wb.dirty.load(Ordering::SeqCst))
            .cloned()
            .collect();
        for wb in snapshot {
            self.flush_writer(wb).await;
        }
    }
}

// ---------------------------------------------------------------------------
// NFSFileSystem
// ---------------------------------------------------------------------------

/// The Drive-backed NFSv3 filesystem handed to `nfsserve`.
pub struct DriveNfs {
    inner: Arc<Inner>,
}

impl DriveNfs {
    pub fn new(inner: Arc<Inner>) -> Self {
        DriveNfs { inner }
    }
}

#[async_trait]
impl NFSFileSystem for DriveNfs {
    fn capabilities(&self) -> VFSCapabilities {
        if self.inner.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    fn root_dir(&self) -> fileid3 {
        ROOT_ID
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = fname_to_string(filename);
        if name == "." {
            return Ok(dirid);
        }
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if dir.kind != NodeKind::Dir {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        if name == ".." {
            return Ok(dir.parent);
        }
        if let Some((id, _)) = self.inner.pending_child(dirid, &name) {
            return Ok(id);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        // Files first (cached), then folders (cached).
        if let Some(f) = tree::find_file(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
        {
            let nd = self.inner.node_from_file(dirid, &dir.uuid, &f);
            return Ok(self.inner.intern(dirid, nd));
        }
        if let Some(f) = tree::find_folder(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
        {
            let nd = self.inner.node_from_folder(dirid, &dir.uuid, &f);
            return Ok(self.inner.intern(dirid, nd));
        }
        Err(nfsstat3::NFS3ERR_NOENT)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let node = self.inner.node(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let size = self.inner.effective_size(id, &node);
        Ok(self.inner.make_fattr(id, node.kind, size, &node.updated_at))
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let node = self.inner.node(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        // Only a size change (truncate/extend) is meaningful for Drive; other
        // attributes (mode/owner/times) are accepted silently.
        if let set_size3::size(sz) = setattr.size {
            if node.kind != NodeKind::File {
                return Err(nfsstat3::NFS3ERR_ISDIR);
            }
            let wb = self.inner.writer_for(id, &node).await?;
            if sz == 0 {
                *wb.materialized.lock().await = true;
            } else {
                wb.ensure_materialized().await.map_err(to_nfs)?;
            }
            {
                let f = wb.file.lock().await;
                f.set_len(sz).await.map_err(|_| nfsstat3::NFS3ERR_IO)?;
                // size + write_gen move together under the file lock, same as
                // `write_at`, so a concurrent flush's snapshot stays consistent.
                wb.size.store(sz, Ordering::SeqCst);
                wb.write_gen.fetch_add(1, Ordering::SeqCst);
            }
            wb.dirty.store(true, Ordering::SeqCst);
            *wb.last_write.lock().unwrap() = Instant::now();
            self.inner.set_node_size(id, sz);
            self.inner.readers.lock().unwrap().remove(&id);
        }
        let size = self.inner.effective_size(id, &node);
        Ok(self.inner.make_fattr(id, node.kind, size, &node.updated_at))
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let node = self.inner.node(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if node.kind != NodeKind::File {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        // A live write buffer is the freshest content; read from it.
        if let Some(wb) = self.inner.writer(id) {
            let size = wb.size.load(Ordering::SeqCst);
            let data = wb.read_at(offset, count as usize).await.map_err(to_nfs)?;
            let eof = offset + data.len() as u64 >= size;
            return Ok((data, eof));
        }
        let rs = self.inner.reader_for(id, &node);
        let data = rs.read_at(offset, count as usize).await.map_err(to_nfs)?;
        let eof = offset + data.len() as u64 >= rs.size;
        Ok((data, eof))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let node = self.inner.node(id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if node.kind != NodeKind::File {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        // Gate by the high-water mark this write would set. checked_add: a
        // client-supplied offset near u64::MAX combined with any len must not
        // silently wrap to a small value and sail past the size gate (release
        // builds wrap on overflow instead of panicking).
        let end = offset.checked_add(data.len() as u64).ok_or(nfsstat3::NFS3ERR_FBIG)?;
        if self.inner.upload_limit.check(end).is_err() {
            return Err(nfsstat3::NFS3ERR_FBIG);
        }
        let wb = self.inner.writer_for(id, &node).await?;
        wb.write_at(offset, data).await.map_err(to_nfs)?;
        let size = wb.size.load(Ordering::SeqCst);
        self.inner.set_node_size(id, size);
        self.inner.readers.lock().unwrap().remove(&id);
        Ok(self.inner.make_fattr(id, NodeKind::File, size, &node.updated_at))
    }

    async fn create(
        &self,
        dirid: fileid3,
        filename: &filename3,
        _attr: sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = fname_to_string(filename);
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if tree::is_virtual(&dir.uuid) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);

        // An existing file of that name is returned as-is (UNCHECKED create).
        if let Some(f) = tree::find_file(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
        {
            let nd = self.inner.node_from_file(dirid, &dir.uuid, &f);
            let id = self.inner.intern(dirid, nd);
            return Ok((id, self.inner.make_fattr(id, NodeKind::File, f.size, &f.updated_at)));
        }

        // Intern a pending node only — the Drive entry is created on first flush,
        // with content, so we never POST a 0-byte file (free/legacy plans 402 on
        // empty files). A file created but never written just never persists.
        let (plain, ftype) = split_name(&name);
        let now = now_rfc3339();
        let nd = NodeData {
            uuid: String::new(),
            parent: dirid,
            parent_uuid: dir.uuid.clone(),
            name: name.clone(),
            kind: NodeKind::File,
            size: 0,
            bucket: creds.bucket().to_string(),
            file_id: None,
            file_type: ftype,
            plain_name: plain,
            updated_at: now.clone(),
        };
        let id = self.inner.intern(dirid, nd);
        self.inner.touch_dir(dirid);
        Ok((id, self.inner.make_fattr(id, NodeKind::File, 0, &now)))
    }

    async fn create_exclusive(
        &self,
        dirid: fileid3,
        filename: &filename3,
    ) -> Result<fileid3, nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = fname_to_string(filename);
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if tree::is_virtual(&dir.uuid) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        if tree::find_file(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
            .is_some()
        {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        // Pending node only; the Drive entry is created on first flush (see `create`).
        let (plain, ftype) = split_name(&name);
        let now = now_rfc3339();
        let nd = NodeData {
            uuid: String::new(),
            parent: dirid,
            parent_uuid: dir.uuid.clone(),
            name: name.clone(),
            kind: NodeKind::File,
            size: 0,
            bucket: creds.bucket().to_string(),
            file_id: None,
            file_type: ftype,
            plain_name: plain,
            updated_at: now,
        };
        let id = self.inner.intern(dirid, nd);
        self.inner.touch_dir(dirid);
        Ok(id)
    }

    async fn mkdir(
        &self,
        dirid: fileid3,
        dirname: &filename3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = fname_to_string(dirname);
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if tree::is_virtual(&dir.uuid) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let existing = tree::find_folder(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?;
        if existing.is_some() {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        let created = api
            .create_folder(&creds.token, &name, &dir.uuid)
            .await
            .map_err(to_nfs)?;
        let folder = tree::created_folder(&created, &name);
        self.inner.cache.record_folder(&dir.uuid, folder.clone());
        let uuid = folder.uuid;
        let now = now_rfc3339();
        let nd = NodeData {
            uuid,
            parent: dirid,
            parent_uuid: dir.uuid.clone(),
            name: name.clone(),
            kind: NodeKind::Dir,
            size: 0,
            bucket: String::new(),
            file_id: None,
            file_type: String::new(),
            plain_name: name,
            updated_at: now.clone(),
        };
        let id = self.inner.intern(dirid, nd);
        self.inner.touch_dir(dirid);
        Ok((id, self.inner.make_fattr(id, NodeKind::Dir, 0, &now)))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let name = fname_to_string(filename);
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if tree::is_virtual(&dir.uuid) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        // Not on Drive yet: drop it locally, nothing to upload or trash. Under
        // the buffer's flush lock, so a flush already uploading it finishes
        // first (and then it *is* on Drive, handled below).
        if let Some((id, _)) = self.inner.pending_child(dirid, &name) {
            let wb = self.inner.writer(id);
            let _g = match &wb {
                Some(wb) => Some(wb.flush_lock.lock().await),
                None => None,
            };
            if self.inner.pending_child(dirid, &name).is_some() {
                // A sweep already holding this buffer and queued behind the
                // flush lock must find nothing left to upload.
                if let Some(wb) = &wb {
                    wb.dirty.store(false, Ordering::SeqCst);
                }
                self.inner.remove_node(id);
                self.inner.touch_dir(dirid);
                return Ok(());
            }
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);

        // Before resolving it: a flush being waited on may still change its
        // uuid (an emptied file is recreated).
        self.quiesce_child(dirid, &name).await;
        if let Some(f) = tree::find_file(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
        {
            if self.inner.delete_permanently {
                api.delete_file(&creds.token, &f.uuid).await.map_err(to_nfs)?;
            } else {
                api.trash_items(&creds.token, json!([{ "uuid": f.uuid, "type": "file" }]))
                    .await
                    .map_err(to_nfs)?;
            }
            self.inner.cache.record_gone(&f.uuid);
            self.inner.cache.invalidate(&dir.uuid);
            self.remove_child(dirid, &name);
            self.inner.touch_dir(dirid);
            return Ok(());
        }
        if let Some(f) = tree::find_folder(&api, &creds.token, &dir.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_nfs)?
        {
            // REMOVE and RMDIR both land here; either way only an empty folder
            // goes (trashing a folder takes its whole subtree). Non-empty: a
            // child on Drive, or a file created here that isn't flushed yet.
            let folder_id = self.inner.inodes.lock().unwrap().by_parent_name.get(&(dirid, name.clone())).copied();
            if folder_id.is_some_and(|id| !self.inner.pending_children(id).is_empty())
                || tree::folder_has_children(&api, &creds.token, &f.uuid, &self.inner.cache)
                    .await
                    .map_err(to_nfs)?
            {
                return Err(nfsstat3::NFS3ERR_NOTEMPTY);
            }
            if self.inner.delete_permanently {
                api.delete_folder(&creds.token, &f.uuid).await.map_err(to_nfs)?;
            } else {
                api.trash_items(&creds.token, json!([{ "uuid": f.uuid, "type": "folder" }]))
                    .await
                    .map_err(to_nfs)?;
            }
            self.inner.cache.record_gone(&f.uuid);
            self.inner.cache.invalidate(&dir.uuid);
            self.inner.cache.invalidate(&f.uuid);
            self.remove_child(dirid, &name);
            self.inner.touch_dir(dirid);
            return Ok(());
        }
        Err(nfsstat3::NFS3ERR_NOENT)
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        if self.inner.read_only {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        let src_name = fname_to_string(from_filename);
        let dst_name = fname_to_string(to_filename);
        let src_dir = self.inner.node(from_dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        let dst_dir = self.inner.node(to_dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if tree::is_virtual(&src_dir.uuid) || tree::is_virtual(&dst_dir.uuid) {
            return Err(nfsstat3::NFS3ERR_ROFS);
        }
        // Unsaved writes to the source are flushed first: the rename drops the
        // node (and its write buffer) under the old name, which would otherwise
        // discard them. That also turns a source that isn't on Drive yet into
        // a real entry the rename below can act on.
        let src_id = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .by_parent_name
            .get(&(from_dirid, src_name.clone()))
            .copied();
        if let Some(wb) = src_id.and_then(|id| self.inner.writer(id)) {
            // A write racing the upload leaves `dirty` set even though the
            // upload itself worked; flush again a couple of times for that.
            // A failed upload bumps `fail_count` instead.
            let mut attempts = 0;
            while wb.dirty.load(Ordering::SeqCst) {
                if attempts == 3 {
                    // Still being written to: ask the client to retry later.
                    return Err(nfsstat3::NFS3ERR_JUKEBOX);
                }
                let fails_before = wb.fail_count.load(Ordering::SeqCst);
                self.inner.flush_writer(wb.clone()).await;
                if wb.fail_count.load(Ordering::SeqCst) > fails_before {
                    // The upload failed; renaming now would lose the data.
                    return Err(nfsstat3::NFS3ERR_IO);
                }
                attempts += 1;
            }
        }
        // One with nothing to flush (created, never written) is just renamed
        // in the inode table.
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        // An existing target on Drive (the "write temp, rename over" save):
        // a folder can't be replaced; a file is replaced (see below).
        let dst_existing = if src_name == dst_name && from_dirid == to_dirid {
            None
        } else {
            // Settle the target before resolving it (see `remove`), but keep
            // its unsaved writes until it is actually replaced below: the
            // rename may still fail (EXIST/NOENT) first.
            self.settle_child(to_dirid, &dst_name).await;
            if tree::find_folder(&api, &creds.token, &dst_dir.uuid, &dst_name, &self.inner.cache)
                .await
                .map_err(to_nfs)?
                .is_some()
            {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            tree::find_file(&api, &creds.token, &dst_dir.uuid, &dst_name, &self.inner.cache)
                .await
                .map_err(to_nfs)?
        };
        if let Some((id, _)) = self.inner.pending_child(from_dirid, &src_name) {
            // Same file id under the new name (the client keeps its handle).
            // The target is replaced: drop its unsaved writes now, and look
            // it up again in case a flush created/recreated it meanwhile.
            let dst_existing = if src_name == dst_name && from_dirid == to_dirid {
                None
            } else if self.quiesce_child(to_dirid, &dst_name).await {
                tree::find_file(&api, &creds.token, &dst_dir.uuid, &dst_name, &self.inner.cache)
                    .await
                    .map_err(to_nfs)?
            } else {
                dst_existing
            };
            self.inner.move_node(from_dirid, &src_name, to_dirid, &dst_dir.uuid, &dst_name);
            // Its write buffer (if any) stays: uploads take the name and folder
            // from the node, so the next flush already uses the new ones.
            let new_id = id;
            if let Some(d) = &dst_existing {
                // Taking over an existing file's name: it becomes that entry,
                // emptied (this source never had content), via the normal
                // replace path on the next flush.
                self.inner.set_node_uuid(new_id, &d.uuid);
                let node = self.inner.node(new_id).ok_or(nfsstat3::NFS3ERR_STALE)?;
                let wb = self.inner.writer_for(new_id, &node).await?;
                *wb.existing_uuid.lock().unwrap() = Some(d.uuid.clone());
                *wb.materialized.lock().await = true;
                {
                    let _f = wb.file.lock().await;
                    wb.write_gen.fetch_add(1, Ordering::SeqCst);
                }
                wb.dirty.store(true, Ordering::SeqCst);
                *wb.last_write.lock().unwrap() = Instant::now();
            }
            self.inner.touch_dir(from_dirid);
            self.inner.touch_dir(to_dirid);
            return Ok(());
        }

        // Resolve the source (file first, then folder).
        let src_file = tree::find_file(&api, &creds.token, &src_dir.uuid, &src_name, &self.inner.cache)
            .await
            .map_err(to_nfs)?;
        let src_item = if let Some(f) = src_file {
            tree::DriveItem::File(f)
        } else {
            match tree::find_folder(&api, &creds.token, &src_dir.uuid, &src_name, &self.inner.cache)
                .await
                .map_err(to_nfs)?
            {
                Some(f) => tree::DriveItem::Folder(f),
                None => return Err(nfsstat3::NFS3ERR_NOENT),
            }
        };
        let uuid = src_item.uuid().to_string();
        let is_folder = src_item.is_folder();
        let cur_name = src_item.name();

        if is_folder && dst_existing.as_ref().is_some_and(|d| d.uuid != uuid) {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        // The rename goes ahead: only now drop the target's unsaved writes (it
        // is being replaced, or — not on Drive yet — overwritten by
        // `move_node` below). A flush that ran since it was resolved may have
        // created or recreated it, so look again (the flush recorded it in
        // the cache, so this is cheap).
        let dst_existing = if src_name == dst_name && from_dirid == to_dirid {
            None
        } else if self.quiesce_child(to_dirid, &dst_name).await {
            tree::find_file(&api, &creds.token, &dst_dir.uuid, &dst_name, &self.inner.cache)
                .await
                .map_err(to_nfs)?
        } else {
            dst_existing
        };

        // Replace an existing target file: trash it first, put it back if
        // the rename then fails.
        let replaced = match dst_existing {
            Some(d) if d.uuid != uuid => {
                if is_folder {
                    return Err(nfsstat3::NFS3ERR_EXIST);
                }
                api.trash_items(&creds.token, json!([{ "uuid": d.uuid, "type": "file" }]))
                    .await
                    .map_err(to_nfs)?;
                self.inner.cache.record_gone(&d.uuid);
                Some(d)
            }
            _ => None,
        };
        let res: anyhow::Result<()> = async {
            if src_dir.uuid != dst_dir.uuid {
                if is_folder {
                    api.move_folder(&creds.token, &uuid, &dst_dir.uuid).await?;
                } else {
                    // Only a move that keeps the name can collide with the
                    // just-trashed target.
                    tree::retry_while_name_held(replaced.is_some() && cur_name == dst_name, || {
                        api.move_file(&creds.token, &uuid, &dst_dir.uuid)
                    })
                    .await?;
                }
                // Recorded now, so a failing rename below can't leave an older
                // record showing the item in its old folder.
                self.inner.cache.record_renamed(&dst_dir.uuid, &src_item, &cur_name);
            }
            if cur_name != dst_name {
                if is_folder {
                    api.rename_folder(&creds.token, &uuid, &dst_name).await?;
                } else {
                    let (plain, ftype) = split_name(&dst_name);
                    tree::retry_while_name_held(replaced.is_some(), || {
                        api.rename_file(&creds.token, &uuid, &plain, &ftype)
                    })
                    .await?;
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            if let Some(d) = replaced {
                match api.move_file(&creds.token, &d.uuid, &dst_dir.uuid).await {
                    Ok(_) => self.inner.cache.record_file(&dst_dir.uuid, d),
                    Err(r) => crate::serve::log::warn(&format!(
                        "[nfs] rename failed, and restoring the replaced '{dst_name}' from the trash also failed: {r:#}"
                    )),
                }
            }
            self.inner.cache.invalidate(&src_dir.uuid);
            return Err(to_nfs(e));
        }
        self.inner.cache.invalidate(&src_dir.uuid);
        self.inner.cache.record_renamed(&dst_dir.uuid, &src_item, &dst_name);
        self.inner.move_node(from_dirid, &src_name, to_dirid, &dst_dir.uuid, &dst_name);
        self.inner.touch_dir(from_dirid);
        self.inner.touch_dir(to_dirid);
        Ok(())
    }

    async fn readdir(
        &self,
        dirid: fileid3,
        start_after: fileid3,
        max_entries: usize,
    ) -> Result<ReadDirResult, nfsstat3> {
        let dir = self.inner.node(dirid).ok_or(nfsstat3::NFS3ERR_STALE)?;
        if dir.kind != NodeKind::Dir {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let (folders, files) = tokio::try_join!(
            tree::list_folders(&api, &creds.token, &dir.uuid, &self.inner.cache),
            tree::list_files_cached(&api, &creds.token, &dir.uuid, &self.inner.cache),
        )
        .map_err(to_nfs)?;

        // Intern every child to a stable id, then order deterministically by id
        // so `start_after` (a previously returned id) resumes correctly.
        let mut all: Vec<(fileid3, NodeKind, u64, String, String)> =
            Vec::with_capacity(folders.len() + files.len());
        for f in &folders {
            let nd = self.inner.node_from_folder(dirid, &dir.uuid, f);
            let id = self.inner.intern(dirid, nd);
            all.push((id, NodeKind::Dir, 0, f.plain_name.clone(), f.updated_at.clone()));
        }
        for f in &files {
            let nd = self.inner.node_from_file(dirid, &dir.uuid, f);
            let id = self.inner.intern(dirid, nd);
            all.push((id, NodeKind::File, f.size, f.display_name(), f.updated_at.clone()));
        }
        // Files created here but not flushed to Drive yet.
        for (id, nd) in self.inner.pending_children(dirid) {
            if !all.iter().any(|e| e.0 == id || e.3 == nd.name) {
                all.push((id, NodeKind::File, nd.size, nd.name, nd.updated_at));
            }
        }
        all.sort_by_key(|e| e.0);

        let mut entries = Vec::new();
        let mut end = true;
        for (id, kind, size, name, updated_at) in all.into_iter().filter(|e| e.0 > start_after) {
            if entries.len() >= max_entries {
                end = false;
                break;
            }
            let size = if kind == NodeKind::File {
                self.inner.writer(id).map(|wb| wb.size.load(Ordering::SeqCst)).unwrap_or(size)
            } else {
                0
            };
            entries.push(DirEntry {
                fileid: id,
                name: string_to_fname(&name),
                attr: self.inner.make_fattr(id, kind, size, &updated_at),
            });
        }
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        _dirid: fileid3,
        _linkname: &filename3,
        _symlink: &nfspath3,
        _attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

impl DriveNfs {
    /// Before resolving the file `name` in `dir` on Drive: let a flush already
    /// uploading it finish (it may create the entry or change its uuid), but
    /// keep its unsaved writes — unlike [`Self::quiesce_child`], for callers
    /// that may still bail out without touching the file.
    async fn settle_child(&self, dir: fileid3, name: &str) {
        let id = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .by_parent_name
            .get(&(dir, name.to_string()))
            .copied();
        if let Some(wb) = id.and_then(|id| self.inner.writer(id)) {
            drop(wb.flush_lock.lock().await);
        }
    }

    /// Before the file `name` in `dir` is deleted or replaced: let a flush
    /// already uploading it finish, and make sure no later one writes it back
    /// (unsaved writes to a file being deleted are moot). Returns whether it
    /// had a write buffer, i.e. whether a flush may have changed it on Drive.
    async fn quiesce_child(&self, dir: fileid3, name: &str) -> bool {
        let id = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .by_parent_name
            .get(&(dir, name.to_string()))
            .copied();
        if let Some(wb) = id.and_then(|id| self.inner.writer(id)) {
            let _g = wb.flush_lock.lock().await;
            wb.dirty.store(false, Ordering::SeqCst);
            return true;
        }
        false
    }

    /// Drop a stale interned child (and its reader/writer) after a mutation.
    fn remove_child(&self, parent: fileid3, name: &str) {
        let id = self
            .inner
            .inodes
            .lock()
            .unwrap()
            .by_parent_name
            .get(&(parent, name.to_string()))
            .copied();
        if let Some(id) = id {
            self.inner.remove_node(id);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: write/flush race on `WriteBuffer`
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a `WriteBuffer` backed by a real temp file but with no Drive
    /// identity (`base_file_id: None`, empty creds), so `write_at` /
    /// `ensure_materialized` never touch the network — only the local file
    /// and the atomics under test.
    async fn test_write_buffer() -> Arc<WriteBuffer> {
        let temp = temp_path(None);
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .await
            .unwrap();
        Arc::new(WriteBuffer {
            fileid: 42,
            temp_path: temp,
            file: tokio::sync::Mutex::new(file),
            materialized: tokio::sync::Mutex::new(false),
            flush_lock: tokio::sync::Mutex::new(()),
            dirty: AtomicBool::new(false),
            size: AtomicU64::new(0),
            write_gen: AtomicU64::new(0),
            last_write: Mutex::new(Instant::now()),
            fail_count: AtomicU32::new(0),
            last_attempt: Mutex::new(Instant::now()),
            existing_uuid: Mutex::new(None),
            bucket: String::new(),
            mnemonic: String::new(),
            net_user: String::new(),
            net_pass: String::new(),
            base_file_id: None,
            base_bucket: String::new(),
            base_size: 0,
        })
    }

    /// Reproduces the core of the flush/write race: a write that lands
    /// between a flush's `(gen, size)` snapshot and the point it would
    /// otherwise unconditionally clear `dirty` must NOT be lost — the old
    /// code's unconditional `wb.dirty.store(false, ..)` would clobber the
    /// `true` the racing write just set, and the buffer's content would
    /// silently never reach Drive. `clear_dirty_if_unchanged` must refuse to
    /// clear `dirty` when a write raced it, and must clear it cleanly when
    /// none did.
    #[tokio::test]
    async fn flush_does_not_clobber_a_racing_write() {
        let wb = test_write_buffer().await;

        wb.write_at(0, b"hello").await.unwrap();
        assert!(wb.dirty.load(Ordering::SeqCst));

        // Mirrors `flush_writer`'s snapshot: taken before the (simulated,
        // out-of-band) upload starts reading the file.
        let gen_before = wb.write_gen.load(Ordering::SeqCst);

        // A write lands while the "upload" is in flight — e.g. a background
        // sweeper's flush is awaiting a network call when another NFS write
        // RPC comes in on the same file.
        wb.write_at(5, b" world").await.unwrap();
        assert_eq!(wb.size.load(Ordering::SeqCst), 11);

        // The flush finishes "uploading" (the stale, pre-race snapshot) and
        // tries to clear dirty using the gen it captured before the race.
        let cleared = wb.clear_dirty_if_unchanged(gen_before);

        assert!(!cleared, "must not report a clean clear when a write raced the flush");
        assert!(
            wb.dirty.load(Ordering::SeqCst),
            "a write that raced the flush must leave dirty=true so the next \
             sweep re-uploads it — losing this would silently drop the write"
        );

        // Next sweep's flush re-snapshots and, with no further writes, is
        // able to clear dirty normally.
        let gen_before_2 = wb.write_gen.load(Ordering::SeqCst);
        let cleared_2 = wb.clear_dirty_if_unchanged(gen_before_2);
        assert!(cleared_2);
        assert!(!wb.dirty.load(Ordering::SeqCst));
    }

    /// Same race, but with a real concurrent task and a timing gap standing
    /// in for the network-bound upload, instead of calling the write inline.
    #[tokio::test]
    async fn concurrent_write_during_simulated_upload_is_not_lost() {
        let wb = test_write_buffer().await;
        wb.write_at(0, b"hello").await.unwrap();

        let gen_before = wb.write_gen.load(Ordering::SeqCst);

        let wb2 = wb.clone();
        let writer_task = tokio::spawn(async move {
            // Stands in for a write RPC arriving mid-upload.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            wb2.write_at(5, b" world").await.unwrap();
        });

        // Stands in for the network-bound upload read.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        writer_task.await.unwrap();

        let cleared = wb.clear_dirty_if_unchanged(gen_before);
        assert!(!cleared);
        assert!(wb.dirty.load(Ordering::SeqCst));
        assert_eq!(wb.size.load(Ordering::SeqCst), 11);
    }

    /// `retry_backoff` must grow with the failure count and cap at
    /// `RETRY_MAX`, never overflow/panic, and never be negative/decreasing.
    #[test]
    fn retry_backoff_grows_and_then_caps() {
        assert_eq!(retry_backoff(0), std::time::Duration::ZERO, "no failure yet ⇒ no backoff");
        assert_eq!(retry_backoff(1), RETRY_BASE);
        assert_eq!(retry_backoff(2), RETRY_BASE * 2);
        assert_eq!(retry_backoff(3), RETRY_BASE * 4);

        let mut prev = std::time::Duration::ZERO;
        for n in 1..10 {
            let d = retry_backoff(n);
            assert!(d <= RETRY_MAX, "backoff must never exceed the cap");
            assert!(d >= prev, "backoff must never shrink as failures accumulate");
            prev = d;
        }
        assert_eq!(retry_backoff(10), RETRY_MAX, "large counts settle at the cap");
        // A pathologically large failure count must not overflow or panic.
        assert_eq!(retry_backoff(u32::MAX), RETRY_MAX);
    }

    /// The core of this fix: a buffer that fails every flush attempt must
    /// never be given up on (it must stay dirty forever, so the data is
    /// never discarded), but the failure bookkeeping that `sweep` consults
    /// before calling `flush_writer` again must show a growing, capped
    /// backoff — not "retry unconditionally every tick" (the old bug, which
    /// hammered the Drive API and the log once a second forever on a
    /// permanently-failing upload).
    #[tokio::test]
    async fn permanently_failing_buffer_backs_off_but_never_gives_up() {
        let wb = test_write_buffer().await;
        wb.write_at(0, b"hello").await.unwrap();
        assert!(wb.dirty.load(Ordering::SeqCst));

        let mut last_backoff = std::time::Duration::ZERO;
        for expected_count in 1..=6u32 {
            // Mirrors what `flush_writer` does on each of its failure paths.
            wb.log_flush_failure("simulated permanent failure");
            assert_eq!(wb.fail_count.load(Ordering::SeqCst), expected_count);
            // Never given up on: still dirty, so the next sweep still retries.
            assert!(wb.dirty.load(Ordering::SeqCst), "a failing upload must never lose its data");

            let backoff = retry_backoff(wb.fail_count.load(Ordering::SeqCst));
            assert!(backoff >= last_backoff, "backoff must grow (or hold at the cap)");
            assert!(backoff <= RETRY_MAX);
            last_backoff = backoff;
        }

        // A later success (e.g. the user freed up quota) resets the streak so
        // a fresh failure afterwards backs off from scratch instead of
        // compounding on the old one.
        wb.record_flush_success();
        assert_eq!(wb.fail_count.load(Ordering::SeqCst), 0);
        assert_eq!(retry_backoff(wb.fail_count.load(Ordering::SeqCst)), std::time::Duration::ZERO);
    }

    /// A cached reader last used at `used` (no stream started, no network).
    fn test_reader(used: Instant) -> Arc<ReadState> {
        Arc::new(ReadState {
            file_id: String::new(),
            bucket: String::new(),
            mnemonic: String::new(),
            net_user: String::new(),
            net_pass: String::new(),
            size: 0,
            stream: tokio::sync::Mutex::new(None),
            recent: tokio::sync::Mutex::new(RecentWindow::new(0)),
            last_used: Mutex::new(used),
        })
    }

    /// NFS has no close: idle readers must be dropped by the sweep, the map
    /// stays bounded (oldest first), and a reader mid-read never goes.
    #[test]
    fn idle_and_excess_readers_are_evicted() {
        let now = Instant::now();
        let stale = now - READER_IDLE - std::time::Duration::from_secs(1);
        let mut readers = HashMap::new();
        readers.insert(1, test_reader(stale));
        readers.insert(2, test_reader(now));
        let busy = test_reader(stale);
        let _in_flight = busy.clone();
        readers.insert(3, busy);

        let mut evict = readers_to_evict(&readers, now, MAX_READERS);
        evict.sort();
        assert_eq!(evict, vec![1], "only the idle, unused one goes");

        // Over the cap: the least recently used of the recent ones go too,
        // busy ones still count but are kept.
        let mut readers = HashMap::new();
        for i in 0..5u64 {
            readers.insert(i, test_reader(now - std::time::Duration::from_secs(10 - i)));
        }
        let busy = test_reader(now - std::time::Duration::from_secs(20));
        let _in_flight = busy.clone();
        readers.insert(99, busy);
        let mut evict = readers_to_evict(&readers, now, 3);
        evict.sort();
        assert_eq!(evict, vec![0, 1, 2], "6 readers, cap 3, one busy ⇒ the 3 oldest idle go");
    }

    /// A reader for a `size`-byte file with no recent-window (every read goes
    /// through the stream), driven by `read_at_with` and fake downloads.
    fn stream_reader(size: u64) -> ReadState {
        ReadState {
            file_id: "file".into(),
            bucket: String::new(),
            mnemonic: String::new(),
            net_user: String::new(),
            net_pass: String::new(),
            size,
            stream: tokio::sync::Mutex::new(None),
            recent: tokio::sync::Mutex::new(RecentWindow::new(0)),
            last_used: Mutex::new(Instant::now()),
        }
    }

    fn fake_start(dl: &crate::serve::read_stream::FakeDownloads) -> impl Fn(u64) -> ReadStream + '_ {
        |start| {
            let (reader, task, failed) = dl.start(start);
            ReadStream { reader, pos: start, task, failed }
        }
    }

    /// A download that dies mid-file is restarted once from where it
    /// stopped, and the read still returns the right bytes.
    #[tokio::test]
    async fn dead_stream_restarts_from_where_it_stopped() {
        let dl = crate::serve::read_stream::FakeDownloads::new(600_000, &[100_000]);
        let rs = stream_reader(600_000);
        let got = rs.read_at_with(0, 600_000, fake_start(&dl)).await.unwrap();
        assert_eq!(got, *dl.data);
        assert_eq!(*dl.starts.lock().unwrap(), vec![0, 100_000]);
    }

    /// A download that keeps dying is an I/O error, never a short/empty read
    /// (EOF) below the file's size — and the dead stream is not left cached
    /// to answer 0 bytes at that offset forever.
    #[tokio::test]
    async fn dead_stream_is_an_error_not_eof() {
        let dl = crate::serve::read_stream::FakeDownloads::new(600_000, &[100_000; 16]);
        let rs = stream_reader(600_000);
        // Bytes before the cut still read fine.
        let head = rs.read_at_with(0, 50_000, fake_start(&dl)).await.unwrap();
        assert_eq!(head, dl.data[..50_000]);
        // A read spanning the cut: restart once, then fail.
        let err = rs.read_at_with(50_000, 100_000, fake_start(&dl)).await.unwrap_err();
        assert!(format!("{err:#}").contains("simulated network drop"), "{err:#}");
        // A retry right at the failure point fails again (no stuck 0-byte Ok).
        for _ in 0..2 {
            assert!(rs.read_at_with(100_000, 4096, fake_start(&dl)).await.is_err());
        }
        // Forward-skip over the cut fails too.
        assert!(rs.read_at_with(150_000, 4096, fake_start(&dl)).await.is_err());
        assert!(rs.stream.lock().await.is_none(), "no dead stream left cached");
    }

    /// A healthy stream still reads to a short final read and then EOF,
    /// including ranged restarts for a backward seek and a range ending
    /// exactly at EOF; a zero-byte file never starts a stream.
    #[tokio::test]
    async fn full_stream_still_reads_to_eof() {
        const LEN: usize = 300_000;
        let dl = crate::serve::read_stream::FakeDownloads::new(LEN, &[]);
        let rs = stream_reader(LEN as u64);
        let mut all = Vec::new();
        loop {
            let chunk = rs.read_at_with(all.len() as u64, 128 * 1024, fake_start(&dl)).await.unwrap();
            if chunk.is_empty() {
                break;
            }
            all.extend_from_slice(&chunk);
        }
        assert_eq!(all, *dl.data);
        assert_eq!(*dl.starts.lock().unwrap(), vec![0], "one stream, read through to EOF");

        let tail = rs.read_at_with(LEN as u64 - 1000, 1000, fake_start(&dl)).await.unwrap();
        assert_eq!(tail, dl.data[LEN - 1000..]);
        let head = rs.read_at_with(0, 1000, fake_start(&dl)).await.unwrap();
        assert_eq!(head, dl.data[..1000]);
        let past = rs.read_at_with(LEN as u64 - 10, 4096, fake_start(&dl)).await.unwrap();
        assert_eq!(past, dl.data[LEN - 10..]);

        let empty = stream_reader(0);
        assert!(empty.read_at_with(0, 4096, |_| unreachable!()).await.unwrap().is_empty());
    }
}
