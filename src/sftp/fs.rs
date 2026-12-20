//! Drive-backed SSH + SFTP handlers for `russh` / `russh-sftp`.
//!
//! `russh` owns the SSH transport, key exchange and auth; `russh-sftp` owns the
//! SFTP subsystem wire protocol. We implement `russh::server::Handler` (accept a
//! session, hand the `sftp` subsystem to the SFTP loop) and
//! `russh_sftp::server::Handler` over Internxt Drive — the SFTP analog of
//! `fuser::Filesystem`.
//!
//! Path-based (no inode table): every op re-resolves the path through the shared
//! folder tree (`crate::serve::tree`), which the short-TTL `FolderCache` keeps
//! cheap. SFTP has explicit open/close, so writes reuse the SMB/FUSE whole-file
//! temp model (materialize existing lazily, upload whole on `close`, replace the
//! Drive entry) and reads reuse the sequential-streaming reader (forward-skip,
//! backward-seek → ranged download).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result as AnyResult;
use rand::RngExt;
use russh::keys::PublicKey;
use russh::server::{Auth, ChannelOpenHandle, Handler as SshHandler, Msg, Server, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle as SftpHandle, Name, OpenFlags, Status, StatusCode,
    Version,
};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, DuplexStream};

use internxt_core::api::DriveApi;
use internxt_core::models::Credentials;
use crate::serve::cache::FolderCache;
use crate::serve::creds::SharedCreds;
use crate::serve::read_stream::{ended_early, StreamFailure, DEAD_STREAM_RESTARTS};
use crate::serve::recent_window::RecentWindow;
use crate::serve::tree::{self, FileItem, FolderItem};

/// Full `st_mode` for a regular file (type bits | rw-r--r--).
const MODE_FILE: u32 = 0o100_644;
/// Full `st_mode` for a directory (type bits | rwxr-xr-x).
const MODE_DIR: u32 = 0o40_755;

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Per-op request trace. Verbose-only: printed just when `--verbose` is set.
pub(crate) fn log(msg: &str) {
    crate::serve::log::trace(msg);
}

/// Map an internal (anyhow) error to an SFTP status. Network/API/IO failures all
/// surface as a generic failure.
fn to_status(e: anyhow::Error) -> StatusCode {
    crate::serve::log::warn(&format!("[sftp] error: {e:#}"));
    StatusCode::Failure
}

/// Credential comparison whose time depends only on the length of `a` (pass the
/// client-supplied value there), not on the expected value or where they differ.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() != b.len()) as u8;
    for (i, x) in a.iter().enumerate() {
        diff |= x ^ b.get(i % b.len().max(1)).copied().unwrap_or(0);
    }
    std::hint::black_box(diff) == 0
}

/// RFC3339 → unix seconds (u32), clamped. Falls back to 0 on parse failure.
fn rfc3339_to_unix(s: &str) -> u32 {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp().clamp(0, u32::MAX as i64) as u32)
        .unwrap_or(0)
}

/// Split a filename into (plainName, extension-without-dot). A leading-dot name
/// like `.env` is treated as having no extension. Mirrors the other backends.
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
    base.join(format!("internxt-sftp-{}.tmp", hex::encode(rnd)))
}

/// Normalize an SFTP path into folder-name components, resolving `.`/`..` and
/// dropping empty segments. The SFTP namespace is absolute; a client's relative
/// `.` resolves to the share root (empty components).
fn norm_components(path: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s.to_string()),
        }
    }
    out
}

fn attrs_file(size: u64, updated_at: &str) -> FileAttributes {
    let t = rfc3339_to_unix(updated_at);
    FileAttributes {
        size: Some(size),
        uid: Some(0),
        user: None,
        gid: Some(0),
        group: None,
        permissions: Some(MODE_FILE),
        atime: Some(t),
        mtime: Some(t),
    }
}

fn attrs_dir(updated_at: &str) -> FileAttributes {
    let t = rfc3339_to_unix(updated_at);
    FileAttributes {
        size: Some(0),
        uid: Some(0),
        user: None,
        gid: Some(0),
        group: None,
        permissions: Some(MODE_DIR),
        atime: Some(t),
        mtime: Some(t),
    }
}

// ---------------------------------------------------------------------------
// Shared backend state
// ---------------------------------------------------------------------------

/// Cloneable, shared server state for the SFTP backend.
pub struct SftpInner {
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
}

impl SftpInner {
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
        SftpInner {
            shared,
            cache,
            root_folder,
            root_updated_at,
            delete_permanently,
            read_only,
            spool_dir,
            upload_sem,
            upload_limit,
            recent_window,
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

    /// Resolve the folder at `components` from the share root.
    async fn resolve_dir(&self, components: &[String]) -> Result<FolderItem, StatusCode> {
        let creds = self.creds();
        let api = DriveApi::for_credentials(&creds);
        tree::resolve_folder(
            &api,
            &creds.token,
            &self.root_folder,
            &self.root_updated_at,
            components,
            &self.cache,
        )
        .await
        .map_err(to_status)?
        .ok_or(StatusCode::NoSuchFile)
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

/// Read-only file body: lazily (re)starts a decrypt stream and serves reads from
/// it. Forward gaps up to [`MAX_FORWARD_SKIP`] skip in-stream; a backward
/// read, or a forward gap past the threshold, restarts as a ranged download of
/// only the covering shards.
struct ReadState {
    file_id: String,
    bucket: String,
    mnemonic: String,
    net_user: String,
    net_pass: String,
    size: u64,
    stream: tokio::sync::Mutex<Option<ReadStream>>,
    recent: tokio::sync::Mutex<RecentWindow>,
}

impl ReadState {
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
                crate::serve::log::warn(&format!("[sftp] read stream error: {e:#}"));
                let _ = failed_tx.set(format!("{e:#}"));
            }
            let _ = writer.shutdown().await;
        });
        ReadStream { reader, pos: start, task, failed }
    }

    async fn read_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, StatusCode> {
        self.read_at_with(offset, len, |start| self.start_stream(start)).await
    }

    /// [`Self::read_at`] with the stream starter injected, so tests can feed
    /// it streams that die mid-file without touching the network.
    async fn read_at_with(
        &self,
        offset: u64,
        len: usize,
        start_stream: impl Fn(u64) -> ReadStream,
    ) -> Result<Vec<u8>, StatusCode> {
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
            // stream already delivered for this read. (Re)start when there is
            // no stream, it is past `at`, or the forward gap is too big to
            // cheaply skip over in-stream.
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
                    let n = stream.reader.read(&mut scratch[..want]).await.map_err(|_| StatusCode::Failure)?;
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
                    let n = stream.reader.read(&mut buf[filled..]).await.map_err(|_| StatusCode::Failure)?;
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
            // reads as a truncated file) — drop the dead stream, restart once
            // from where it stopped, then fail the read.
            let why = ended_early(stream.pos, self.size, &stream.failed);
            *guard = None;
            if restarts == DEAD_STREAM_RESTARTS {
                crate::serve::log::warn(&format!("[sftp] {why}"));
                return Err(StatusCode::Failure);
            }
            restarts += 1;
            crate::serve::log::warn(&format!("[sftp] {why}; restarting"));
        }
        self.recent.lock().await.push(&buf, offset);
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// Write handle: temp-file-backed whole-file model (ported from the SMB backend)
// ---------------------------------------------------------------------------

struct WriteState {
    inner: Arc<SftpInner>,
    temp_path: PathBuf,
    file: tokio::sync::Mutex<tokio::fs::File>,
    materialized: tokio::sync::Mutex<bool>,
    dirty: AtomicBool,
    finalized: AtomicBool,
    size: AtomicU64,
    parent_uuid: String,
    plain: String,
    ftype: String,
    bucket: String,
    mnemonic: String,
    net_user: String,
    net_pass: String,
    existing_uuid: Mutex<Option<String>>,
    base_file_id: Option<String>,
    base_bucket: String,
    base_size: u64,
    /// Opened with `SSH_FXF_APPEND`: every write lands at the current end of
    /// file, whatever offset the client sent.
    append: bool,
}

impl WriteState {
    async fn ensure_materialized(&self) -> Result<(), StatusCode> {
        let mut done = self.materialized.lock().await;
        if *done {
            return Ok(());
        }
        if let Some(fid) = &self.base_file_id {
            if self.base_size > 0 {
                let net = crate::net_client::network_api(&self.net_user, &self.net_pass);
                let mut f = self.file.lock().await;
                f.seek(std::io::SeekFrom::Start(0))
                    .await
                    .map_err(|_| StatusCode::Failure)?;
                internxt_core::transfer::download_file_to_writer(
                    &net,
                    &self.mnemonic,
                    &self.base_bucket,
                    fid,
                    &mut *f,
                    None,
                )
                .await
                .map_err(to_status)?;
                f.flush().await.map_err(|_| StatusCode::Failure)?;
                self.size.store(self.base_size, Ordering::SeqCst);
            }
        }
        *done = true;
        Ok(())
    }

    /// Truncate or extend the spooled content to `new_size` (ftruncate /
    /// setstat-with-size). Shrinking to 0 skips materializing the old content;
    /// any other size keeps the existing bytes, so they're downloaded first.
    async fn set_size(&self, new_size: u64) -> Result<(), StatusCode> {
        if new_size == self.size.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.upload_limit.check(new_size).map_err(to_status)?;
        if new_size == 0 {
            *self.materialized.lock().await = true;
        } else {
            self.ensure_materialized().await?;
        }
        {
            let f = self.file.lock().await;
            f.set_len(new_size).await.map_err(|_| StatusCode::Failure)?;
        }
        self.size.store(new_size, Ordering::SeqCst);
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn finalize(&self) -> Result<(), StatusCode> {
        if self.finalized.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if !self.dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        {
            let mut f = self.file.lock().await;
            f.flush().await.map_err(|_| StatusCode::Failure)?;
        }
        let size = self.size.load(Ordering::SeqCst);
        self.inner.upload_limit.check(size).map_err(to_status)?;

        let creds = self.inner.creds();
        let token = &creds.token;
        let api = DriveApi::for_credentials(&creds);
        let net = crate::net_client::network_api(&self.net_user, &self.net_pass);

        let _permit = self.inner.acquire_upload().await;
        let file_id = if size == 0 {
            String::new()
        } else {
            internxt_core::transfer::upload_file_to_network(
                &net,
                &self.bucket,
                &self.mnemonic,
                &self.temp_path,
                size,
                None,
            )
            .await
            .map_err(to_status)?
        };
        let now = now_rfc3339();
        let old = self.existing_uuid.lock().unwrap().clone();
        let created = match &old {
            Some(old_uuid) => api
                .replace_file_or_recreate(
                    token,
                    old_uuid,
                    &file_id,
                    size,
                    &self.plain,
                    &self.ftype,
                    &self.parent_uuid,
                    &self.bucket,
                    &now,
                    &now,
                )
                .await
                .map_err(to_status)?,
            None => api
                .create_file_entry(
                    token,
                    &self.plain,
                    &self.ftype,
                    size,
                    &self.parent_uuid,
                    &file_id,
                    &self.bucket,
                    &now,
                    &now,
                )
                .await
                .map_err(to_status)?,
        };
        let file_uuid = created.uuid.clone();

        crate::serve::thumbnail::upload_thumbnail_best_effort(
            &net, &api, token, &self.bucket, &self.mnemonic, &file_uuid, &self.ftype,
            &self.temp_path, size, "sftp",
        )
        .await;
        // New/updated file must show up immediately for this process's own
        // subsequent listing/lookup — recorded, since the listing lags.
        if let Some(old_uuid) = &old
            && *old_uuid != file_uuid
        {
            self.inner.cache.record_gone(old_uuid);
        }
        self.inner.cache.record_file(
            &self.parent_uuid,
            tree::FileItem::written(&created.uuid, &self.plain, &self.ftype, size, &file_id, &self.bucket, &now),
        );
        Ok(())
    }
}

impl Drop for WriteState {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.temp_path);
    }
}

// ---------------------------------------------------------------------------
// Open handles (per SFTP session)
// ---------------------------------------------------------------------------

/// A directory listing snapshotted at OPENDIR and paged out across repeated
/// READDIR calls (`pos` = next entry to send), followed by an `Eof`. Paging is
/// required: clients cap an SFTP packet (OpenSSH at 256 KiB, the spec only
/// guarantees 34000 bytes), so one reply holding a large directory is dropped.
struct DirState {
    files: Vec<File>,
    pos: usize,
}

/// Encoded-byte budget for one SSH_FXP_NAME reply's entries, well under the
/// 34000-byte packet size every SFTP implementation must accept.
const READDIR_BATCH_BYTES: usize = 16 * 1024;

/// Upper bound on one entry's wire size in an SSH_FXP_NAME reply (protocol v3):
/// two length-prefixed strings plus attrs (flags, size, uid/gid, permissions,
/// atime/mtime — at most 32 bytes; v3 sends no user/group names).
fn name_entry_wire_len(f: &File) -> usize {
    4 + f.filename.len() + 4 + f.longname.len() + 32
}

/// End index of the READDIR batch starting at `start`: as many entries as fit
/// in `budget` encoded bytes, but always at least one (an over-long single
/// entry goes out alone rather than stalling the listing). `start` must be
/// `< files.len()`.
fn readdir_batch_end(files: &[File], start: usize, budget: usize) -> usize {
    let mut end = start;
    let mut used = 0;
    while end < files.len() {
        let len = name_entry_wire_len(&files[end]);
        if end > start && used + len > budget {
            break;
        }
        used += len;
        end += 1;
    }
    end
}

enum Handle {
    Read { size: u64, updated_at: String, state: Box<ReadState> },
    Write(Arc<WriteState>),
    Dir(DirState),
}

// ---------------------------------------------------------------------------
// SSH server + session
// ---------------------------------------------------------------------------

/// `russh::server::Server` factory: one `SshSession` per TCP connection.
pub struct SshServer {
    inner: Arc<SftpInner>,
    username: String,
    password: Option<String>,
}

impl SshServer {
    pub fn new(inner: Arc<SftpInner>, username: String, password: Option<String>) -> Self {
        SshServer { inner, username, password }
    }
}

impl Server for SshServer {
    type Handler = SshSession;
    fn new_client(&mut self, _peer: Option<SocketAddr>) -> SshSession {
        SshSession {
            inner: self.inner.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            clients: HashMap::new(),
        }
    }
}

/// Per-connection SSH handler. Authenticates the client and, on an `sftp`
/// subsystem request, hands the channel stream to the SFTP loop.
pub struct SshSession {
    inner: Arc<SftpInner>,
    username: String,
    password: Option<String>,
    clients: HashMap<ChannelId, Channel<Msg>>,
}

impl SshHandler for SshSession {
    type Error = anyhow::Error;

    /// Password is the only method this server accepts (`none`, publickey and
    /// keyboard-interactive all reject; `serve` also advertises only
    /// `password`). With no `--sftp-password` any password is taken — `serve`
    /// only allows that on a loopback bind.
    async fn auth_password(&mut self, user: &str, password: &str) -> AnyResult<Auth> {
        let user_ok = ct_eq(user.as_bytes(), self.username.as_bytes());
        let pass_ok = match &self.password {
            Some(pw) => ct_eq(password.as_bytes(), pw.as_bytes()),
            None => true,
        };
        if user_ok & pass_ok {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn auth_publickey(&mut self, _user: &str, _key: &PublicKey) -> AnyResult<Auth> {
        // Force password auth (public keys aren't provisioned for this share).
        Ok(Auth::Reject {
            proceed_with_methods: None,
            partial_success: false,
        })
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> AnyResult<()> {
        reply.accept().await;
        self.clients.insert(channel.id(), channel);
        Ok(())
    }

    async fn channel_eof(&mut self, channel: ChannelId, session: &mut Session) -> AnyResult<()> {
        session.close(channel)?;
        Ok(())
    }

    /// No remote commands: this is an SFTP-only server. Refuse explicitly —
    /// russh's default leaves the request unanswered, and a client that
    /// probes with `exec` (rclone detects the remote shell that way unless
    /// `shell_type` is set) then waits on it forever.
    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        _data: &[u8],
        session: &mut Session,
    ) -> AnyResult<()> {
        session.channel_failure(channel_id)?;
        Ok(())
    }

    /// No interactive shell either; same reason as `exec_request`.
    async fn shell_request(&mut self, channel_id: ChannelId, session: &mut Session) -> AnyResult<()> {
        session.channel_failure(channel_id)?;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> AnyResult<()> {
        if name == "sftp" {
            if let Some(channel) = self.clients.remove(&channel_id) {
                let sftp = SftpSession::new(self.inner.clone());
                session.channel_success(channel_id)?;
                russh_sftp::server::run(channel.into_stream(), sftp).await;
            } else {
                session.channel_failure(channel_id)?;
            }
        } else {
            session.channel_failure(channel_id)?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// SFTP session (one per subsystem request; driven by a single task loop)
// ---------------------------------------------------------------------------

/// Per-SFTP-subsystem handler. Owns the open-handle table for this session; the
/// `russh-sftp` loop drives it sequentially so no locking is needed on the map.
pub struct SftpSession {
    inner: Arc<SftpInner>,
    handles: HashMap<String, Handle>,
    next_handle: u64,
    version: Option<u32>,
}

impl SftpSession {
    fn new(inner: Arc<SftpInner>) -> Self {
        SftpSession {
            inner,
            handles: HashMap::new(),
            next_handle: 0,
            version: None,
        }
    }

    fn new_handle_id(&mut self) -> String {
        let id = self.next_handle;
        self.next_handle += 1;
        format!("h{id}")
    }

    fn ro(&self) -> Result<(), StatusCode> {
        if self.inner.read_only {
            Err(StatusCode::PermissionDenied)
        } else {
            Ok(())
        }
    }

    /// Stat a path → attributes (folder first, then file).
    async fn stat_path(&self, path: &str) -> Result<FileAttributes, StatusCode> {
        let comps = norm_components(path);
        if comps.is_empty() {
            return Ok(attrs_dir(&self.inner.root_updated_at));
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = &name[0];
        let parent = self.inner.resolve_dir(parent_comps).await?;
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        if let Some(f) = tree::find_folder(&api, &creds.token, &parent.uuid, name, &self.inner.cache)
            .await
            .map_err(to_status)?
        {
            return Ok(attrs_dir(&f.updated_at));
        }
        if let Some(f) = tree::find_file(&api, &creds.token, &parent.uuid, name, &self.inner.cache)
            .await
            .map_err(to_status)?
        {
            return Ok(attrs_file(f.size, &f.updated_at));
        }
        Err(StatusCode::NoSuchFile)
    }

    /// Build a read handle for an existing file.
    fn open_read(&self, creds: &Credentials, f: FileItem) -> Handle {
        let bucket = if f.bucket.is_empty() {
            creds.bucket().to_string()
        } else {
            f.bucket.clone()
        };
        Handle::Read {
            size: f.size,
            updated_at: f.updated_at.clone(),
            state: Box::new(ReadState {
                file_id: f.file_id.clone().unwrap_or_default(),
                bucket,
                mnemonic: creds.mnemonic().to_string(),
                net_user: creds.net_user().to_string(),
                net_pass: creds.net_pass().to_string(),
                size: f.size,
                stream: tokio::sync::Mutex::new(None),
                recent: tokio::sync::Mutex::new(RecentWindow::new(self.inner.recent_window)),
            }),
        }
    }

    /// Build a temp-file-backed write handle. `existing` = the Drive file being
    /// replaced (None for a brand-new file); `truncate` skips materializing the
    /// old content (the handle starts empty). Otherwise the handle reports the
    /// existing size and downloads the old content only once it's touched.
    async fn open_write(
        &self,
        creds: &Credentials,
        parent_uuid: &str,
        name: &str,
        existing: Option<FileItem>,
        truncate: bool,
        append: bool,
    ) -> Result<Arc<WriteState>, StatusCode> {
        let temp = temp_path(self.inner.spool_dir.as_deref());
        let file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .await
            .map_err(|_| StatusCode::Failure)?;
        let (plain, ftype) = split_name(name);
        let brand_new = existing.is_none();
        let (existing_uuid, base_file_id, base_bucket, base_size) = match &existing {
            Some(f) => {
                let base_bucket = if f.bucket.is_empty() {
                    creds.bucket().to_string()
                } else {
                    f.bucket.clone()
                };
                (Some(f.uuid.clone()), f.file_id.clone(), base_bucket, f.size)
            }
            None => (None, None, creds.bucket().to_string(), 0),
        };
        let ws = WriteState {
            inner: self.inner.clone(),
            temp_path: temp,
            file: tokio::sync::Mutex::new(file),
            materialized: tokio::sync::Mutex::new(brand_new || truncate),
            dirty: AtomicBool::new(brand_new || truncate),
            finalized: AtomicBool::new(false),
            size: AtomicU64::new(if truncate { 0 } else { base_size }),
            parent_uuid: parent_uuid.to_string(),
            plain,
            ftype,
            bucket: creds.bucket().to_string(),
            mnemonic: creds.mnemonic().to_string(),
            net_user: creds.net_user().to_string(),
            net_pass: creds.net_pass().to_string(),
            existing_uuid: Mutex::new(existing_uuid),
            base_file_id,
            base_bucket,
            base_size,
            append,
        };
        Ok(Arc::new(ws))
    }
}

/// Whether a write open starts from empty content rather than the existing
/// file's: only an explicit `SSH_FXF_TRUNC`, or a file that doesn't exist yet.
/// A write-only open without TRUNC (append, resume, write at an offset) must
/// keep the old bytes, exactly like a read+write one.
fn open_truncates(exists: bool, pflags: OpenFlags) -> bool {
    !exists || pflags.contains(OpenFlags::TRUNCATE)
}

impl russh_sftp::server::Handler for SftpSession {
    type Error = StatusCode;

    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, StatusCode> {
        if self.version.is_some() {
            return Err(StatusCode::ConnectionLost);
        }
        self.version = Some(version);
        Ok(Version::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, StatusCode> {
        let comps = norm_components(&path);
        let canonical = format!("/{}", comps.join("/"));
        Ok(Name {
            id,
            files: vec![File::dummy(canonical)],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        log(&format!("[STAT] {path}"));
        let attrs = self.stat_path(&path).await?;
        Ok(Attrs { id, attrs })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        log(&format!("[LSTAT] {path}"));
        let attrs = self.stat_path(&path).await?;
        Ok(Attrs { id, attrs })
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, StatusCode> {
        let attrs = match self.handles.get(&handle) {
            Some(Handle::Read { size, updated_at, .. }) => attrs_file(*size, updated_at),
            Some(Handle::Write(ws)) => {
                let size = ws.size.load(Ordering::SeqCst);
                attrs_file(size, &now_rfc3339())
            }
            Some(Handle::Dir(_)) => attrs_dir(&now_rfc3339()),
            None => return Err(StatusCode::Failure),
        };
        Ok(Attrs { id, attrs })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        // Drive has no arbitrary attribute setting; perms/times are accepted
        // silently so tools that chmod/utimes after upload don't fail the
        // transfer. A size (truncate(2)) is real content though: rewrite the
        // file through a one-shot write handle, same path as open+ftruncate+close.
        let Some(new_size) = attrs.size else {
            return Ok(ok_status(id));
        };
        log(&format!("[SETSTAT] {path} size={new_size}"));
        let comps = norm_components(&path);
        if comps.is_empty() {
            return Err(StatusCode::PermissionDenied);
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = name[0].clone();
        let parent = self.inner.resolve_dir(parent_comps).await?;
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let Some(existing) = tree::find_file(&api, &creds.token, &parent.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_status)?
        else {
            // A folder has no size to change; a missing path is an error.
            return match tree::find_folder(&api, &creds.token, &parent.uuid, &name, &self.inner.cache)
                .await
                .map_err(to_status)?
            {
                Some(_) => Ok(ok_status(id)),
                None => Err(StatusCode::NoSuchFile),
            };
        };
        if existing.size == new_size {
            return Ok(ok_status(id));
        }
        self.ro()?;
        if tree::is_virtual(&parent.uuid) {
            return Err(StatusCode::PermissionDenied);
        }
        let ws = self
            .open_write(&creds, &parent.uuid, &name, Some(existing), new_size == 0, false)
            .await?;
        ws.set_size(new_size).await?;
        ws.finalize().await?;
        Ok(ok_status(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        // Only a size (ftruncate) does anything; see `setstat`.
        let Some(new_size) = attrs.size else {
            return Ok(ok_status(id));
        };
        match self.handles.get(&handle) {
            Some(Handle::Write(ws)) => {
                ws.set_size(new_size).await?;
                Ok(ok_status(id))
            }
            // ftruncate on a handle not opened for writing (POSIX: EBADF/EINVAL).
            Some(Handle::Read { size, .. }) if *size != new_size => Err(StatusCode::PermissionDenied),
            Some(_) => Ok(ok_status(id)),
            None => Err(StatusCode::Failure),
        }
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<SftpHandle, StatusCode> {
        log(&format!("[OPENDIR] {path}"));
        let comps = norm_components(&path);
        let dir = self.inner.resolve_dir(&comps).await?;
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let (folders, files) = tokio::try_join!(
            tree::list_folders(&api, &creds.token, &dir.uuid, &self.inner.cache),
            tree::list_files_cached(&api, &creds.token, &dir.uuid, &self.inner.cache),
        )
        .map_err(to_status)?;
        let mut list: Vec<File> = Vec::with_capacity(folders.len() + files.len() + 2);
        list.push(File::new(".", attrs_dir(&dir.updated_at)));
        list.push(File::new("..", attrs_dir(&dir.updated_at)));
        for f in &folders {
            list.push(File::new(f.plain_name.clone(), attrs_dir(&f.updated_at)));
        }
        for f in &files {
            list.push(File::new(f.display_name(), attrs_file(f.size, &f.updated_at)));
        }
        let handle = self.new_handle_id();
        self.handles.insert(
            handle.clone(),
            Handle::Dir(DirState { files: list, pos: 0 }),
        );
        Ok(SftpHandle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, StatusCode> {
        match self.handles.get_mut(&handle) {
            Some(Handle::Dir(dir)) => {
                if dir.pos >= dir.files.len() {
                    return Err(StatusCode::Eof);
                }
                let end = readdir_batch_end(&dir.files, dir.pos, READDIR_BATCH_BYTES);
                let files = dir.files[dir.pos..end].to_vec();
                dir.pos = end;
                Ok(Name { id, files })
            }
            _ => Err(StatusCode::Failure),
        }
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<SftpHandle, StatusCode> {
        log(&format!("[OPEN] {filename} {pflags:?}"));
        let comps = norm_components(&filename);
        if comps.is_empty() {
            return Err(StatusCode::Failure);
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = name[0].clone();
        let parent = self.inner.resolve_dir(parent_comps).await?;
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let existing = tree::find_file(&api, &creds.token, &parent.uuid, &name, &self.inner.cache)
            .await
            .map_err(to_status)?;

        let want_write = pflags.contains(OpenFlags::WRITE)
            || pflags.contains(OpenFlags::CREATE)
            || pflags.contains(OpenFlags::TRUNCATE);

        let handle = if want_write {
            self.ro()?;
            if tree::is_virtual(&parent.uuid) {
                return Err(StatusCode::PermissionDenied);
            }
            if pflags.contains(OpenFlags::EXCLUDE) && existing.is_some() {
                return Err(StatusCode::Failure);
            }
            if existing.is_none() && !pflags.contains(OpenFlags::CREATE) {
                return Err(StatusCode::NoSuchFile);
            }
            // Only TRUNC empties the file (default SFTP put uses
            // WRITE|CREATE|TRUNC, so that's the common path); append, resume
            // and in-place writes keep the old content, materialized lazily.
            let truncate = open_truncates(existing.is_some(), pflags);
            let append = pflags.contains(OpenFlags::APPEND);
            Handle::Write(
                self.open_write(&creds, &parent.uuid, &name, existing, truncate, append)
                    .await?,
            )
        } else {
            let f = existing.ok_or(StatusCode::NoSuchFile)?;
            self.open_read(&creds, f)
        };

        let hid = self.new_handle_id();
        self.handles.insert(hid.clone(), handle);
        Ok(SftpHandle { id, handle: hid })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, StatusCode> {
        match self.handles.get(&handle) {
            Some(Handle::Read { state, .. }) => {
                let data = state.read_at(offset, len as usize).await?;
                if data.is_empty() {
                    Err(StatusCode::Eof)
                } else {
                    Ok(Data { id, data })
                }
            }
            Some(Handle::Write(ws)) => {
                ws.ensure_materialized().await?;
                let mut f = ws.file.lock().await;
                f.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|_| StatusCode::Failure)?;
                let mut buf = vec![0u8; len as usize];
                let mut filled = 0;
                while filled < buf.len() {
                    let n = f.read(&mut buf[filled..]).await.map_err(|_| StatusCode::Failure)?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                buf.truncate(filled);
                if buf.is_empty() {
                    Err(StatusCode::Eof)
                } else {
                    Ok(Data { id, data: buf })
                }
            }
            _ => Err(StatusCode::Failure),
        }
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        let ws = match self.handles.get(&handle) {
            Some(Handle::Write(ws)) => ws.clone(),
            _ => return Err(StatusCode::PermissionDenied),
        };
        // checked_add: a client-supplied offset near u64::MAX combined with any
        // len must not silently wrap to a small value and sail past the size
        // gate below (release builds wrap on overflow instead of panicking).
        // APPEND: the client's offset is ignored; the write lands at the end
        // of the (materialized) content. `size` is the pre-download size until
        // then, which is what the old content will occupy.
        let offset = if ws.append {
            ws.size.load(Ordering::SeqCst)
        } else {
            offset
        };
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| to_status(anyhow::anyhow!("write offset {offset} + len {} overflows", data.len())))?;
        ws.inner.upload_limit.check(end).map_err(to_status)?;
        ws.ensure_materialized().await?;
        {
            let mut f = ws.file.lock().await;
            f.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|_| StatusCode::Failure)?;
            f.write_all(&data).await.map_err(|_| StatusCode::Failure)?;
        }
        ws.size.fetch_max(end, Ordering::SeqCst);
        ws.dirty.store(true, Ordering::SeqCst);
        Ok(ok_status(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, StatusCode> {
        if let Some(Handle::Write(ws)) = self.handles.remove(&handle) {
            ws.finalize().await?;
        }
        Ok(ok_status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: FileAttributes,
    ) -> Result<Status, StatusCode> {
        log(&format!("[MKDIR] {path}"));
        self.ro()?;
        let comps = norm_components(&path);
        if comps.is_empty() {
            return Err(StatusCode::Failure);
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = &name[0];
        let parent = self.inner.resolve_dir(parent_comps).await?;
        if tree::is_virtual(&parent.uuid) {
            return Err(StatusCode::PermissionDenied);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let existing = tree::find_folder(&api, &creds.token, &parent.uuid, name, &self.inner.cache)
            .await
            .map_err(to_status)?;
        if existing.is_some() {
            return Err(StatusCode::Failure);
        }
        let created = api
            .create_folder(&creds.token, name, &parent.uuid)
            .await
            .map_err(to_status)?;
        self.inner.cache.record_folder(&parent.uuid, tree::created_folder(&created, name));
        Ok(ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        log(&format!("[RMDIR] {path}"));
        self.ro()?;
        let comps = norm_components(&path);
        if comps.is_empty() {
            return Err(StatusCode::PermissionDenied);
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = &name[0];
        let parent = self.inner.resolve_dir(parent_comps).await?;
        if tree::is_virtual(&parent.uuid) {
            return Err(StatusCode::PermissionDenied);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let f = tree::find_folder(&api, &creds.token, &parent.uuid, name, &self.inner.cache)
            .await
            .map_err(to_status)?
            .ok_or(StatusCode::NoSuchFile)?;
        // Only an empty folder goes (trashing one takes its whole subtree).
        // SFTP v3 has no "not empty" status; OpenSSH's server answers FAILURE.
        if tree::folder_has_children(&api, &creds.token, &f.uuid, &self.inner.cache)
            .await
            .map_err(to_status)?
        {
            log(&format!("[RMDIR] {path}: not empty"));
            return Err(StatusCode::Failure);
        }
        if self.inner.delete_permanently {
            api.delete_folder(&creds.token, &f.uuid).await.map_err(to_status)?;
        } else {
            api.trash_items(&creds.token, json!([{ "uuid": f.uuid, "type": "folder" }]))
                .await
                .map_err(to_status)?;
        }
        self.inner.cache.record_gone(&f.uuid);
        self.inner.cache.invalidate(&parent.uuid);
        self.inner.cache.invalidate(&f.uuid);
        Ok(ok_status(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<Status, StatusCode> {
        log(&format!("[REMOVE] {filename}"));
        self.ro()?;
        let comps = norm_components(&filename);
        if comps.is_empty() {
            return Err(StatusCode::Failure);
        }
        let (parent_comps, name) = comps.split_at(comps.len() - 1);
        let name = &name[0];
        let parent = self.inner.resolve_dir(parent_comps).await?;
        if tree::is_virtual(&parent.uuid) {
            return Err(StatusCode::PermissionDenied);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);
        let f = tree::find_file(&api, &creds.token, &parent.uuid, name, &self.inner.cache)
            .await
            .map_err(to_status)?
            .ok_or(StatusCode::NoSuchFile)?;
        if self.inner.delete_permanently {
            api.delete_file(&creds.token, &f.uuid).await.map_err(to_status)?;
        } else {
            api.trash_items(&creds.token, json!([{ "uuid": f.uuid, "type": "file" }]))
                .await
                .map_err(to_status)?;
        }
        self.inner.cache.record_gone(&f.uuid);
        self.inner.cache.invalidate(&parent.uuid);
        Ok(ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<Status, StatusCode> {
        log(&format!("[RENAME] {oldpath} -> {newpath}"));
        self.ro()?;
        let src = norm_components(&oldpath);
        let dst = norm_components(&newpath);
        if src.is_empty() || dst.is_empty() {
            return Err(StatusCode::Failure);
        }
        let (src_parent_c, src_name) = src.split_at(src.len() - 1);
        let (dst_parent_c, dst_name) = dst.split_at(dst.len() - 1);
        let src_name = src_name[0].clone();
        let dst_name = dst_name[0].clone();
        let src_parent = self.inner.resolve_dir(src_parent_c).await?;
        let dst_parent = self.inner.resolve_dir(dst_parent_c).await?;
        if tree::is_virtual(&src_parent.uuid) || tree::is_virtual(&dst_parent.uuid) {
            return Err(StatusCode::PermissionDenied);
        }
        let creds = self.inner.creds();
        let api = DriveApi::for_credentials(&creds);

        // Resolve the source (file first, then folder).
        let src_file = tree::find_file(&api, &creds.token, &src_parent.uuid, &src_name, &self.inner.cache)
            .await
            .map_err(to_status)?;
        let src_item = if let Some(f) = src_file {
            tree::DriveItem::File(f)
        } else {
            match tree::find_folder(&api, &creds.token, &src_parent.uuid, &src_name, &self.inner.cache)
                .await
                .map_err(to_status)?
            {
                Some(f) => tree::DriveItem::Folder(f),
                None => return Err(StatusCode::NoSuchFile),
            }
        };
        let uuid = src_item.uuid().to_string();
        let is_folder = src_item.is_folder();
        let cur_name = src_item.name();

        // Reject if the destination name already exists.
        let dst_file_clash =
            tree::find_file(&api, &creds.token, &dst_parent.uuid, &dst_name, &self.inner.cache)
                .await
                .map_err(to_status)?
                .is_some();
        let dst_folder_clash =
            tree::find_folder(&api, &creds.token, &dst_parent.uuid, &dst_name, &self.inner.cache)
                .await
                .map_err(to_status)?
                .is_some();
        let clashes = dst_file_clash || dst_folder_clash;
        if clashes && !(src_parent.uuid == dst_parent.uuid && cur_name == dst_name) {
            return Err(StatusCode::Failure);
        }

        if src_parent.uuid != dst_parent.uuid {
            if is_folder {
                api.move_folder(&creds.token, &uuid, &dst_parent.uuid)
                    .await
                    .map_err(to_status)?;
            } else {
                api.move_file(&creds.token, &uuid, &dst_parent.uuid)
                    .await
                    .map_err(to_status)?;
            }
            // Recorded now, so a failing rename below can't leave an older
            // record showing the item in its old folder.
            self.inner.cache.record_renamed(&dst_parent.uuid, &src_item, &cur_name);
        }
        if cur_name != dst_name {
            if is_folder {
                api.rename_folder(&creds.token, &uuid, &dst_name)
                    .await
                    .map_err(to_status)?;
            } else {
                let (plain, ftype) = split_name(&dst_name);
                api.rename_file(&creds.token, &uuid, &plain, &ftype)
                    .await
                    .map_err(to_status)?;
            }
        }
        self.inner.cache.invalidate(&src_parent.uuid);
        self.inner.cache.record_renamed(&dst_parent.uuid, &src_item, &dst_name);
        Ok(ok_status(id))
    }
}

/// A success `SSH_FXP_STATUS`.
fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_open_truncates_only_on_trunc_or_new_file() {
        let w = OpenFlags::WRITE;
        // Existing file: append / resume / offset write keep content.
        assert!(!open_truncates(true, w));
        assert!(!open_truncates(true, w | OpenFlags::APPEND));
        assert!(!open_truncates(true, w | OpenFlags::CREATE));
        assert!(!open_truncates(true, w | OpenFlags::READ));
        // Explicit TRUNC empties it.
        assert!(open_truncates(true, w | OpenFlags::CREATE | OpenFlags::TRUNCATE));
        // A brand-new file always starts empty.
        assert!(open_truncates(false, w | OpenFlags::CREATE));
    }

    /// Wire size of one entry as russh-sftp actually encodes it.
    fn encoded_len(f: &File) -> usize {
        russh_sftp::ser::to_bytes(f).unwrap().len()
    }

    /// Page a listing the way `readdir` does; returns the batches.
    fn page(files: &[File], budget: usize) -> Vec<&[File]> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < files.len() {
            let end = readdir_batch_end(files, pos, budget);
            assert!(end > pos, "a batch must make progress");
            out.push(&files[pos..end]);
            pos = end;
        }
        out
    }

    #[test]
    fn readdir_pages_large_listing_under_byte_budget() {
        let mut files = vec![
            File::new(".", attrs_dir("2024-01-01T00:00:00Z")),
            File::new("..", attrs_dir("2024-01-01T00:00:00Z")),
        ];
        for i in 0..800 {
            let name = format!("{i:04}-{}", "x".repeat(200));
            files.push(File::new(name, attrs_file(u64::MAX, "2024-01-01T00:00:00Z")));
        }
        // The estimate never undercounts the real encoding.
        for f in &files {
            assert!(name_entry_wire_len(f) >= encoded_len(f));
        }

        let batches = page(&files, READDIR_BATCH_BYTES);
        assert!(batches.len() > 1);
        for b in &batches {
            let bytes: usize = b.iter().map(encoded_len).sum();
            assert!(bytes <= READDIR_BATCH_BYTES, "batch of {bytes} bytes");
        }
        // Order preserved, nothing lost or duplicated.
        let names: Vec<&str> = batches
            .iter()
            .flat_map(|b| b.iter())
            .map(|f| f.filename.as_str())
            .collect();
        let want: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
        assert_eq!(names, want);
    }

    #[test]
    fn readdir_sends_an_oversized_entry_alone() {
        let big = File::new("y".repeat(5000), attrs_file(1, "2024-01-01T00:00:00Z"));
        let small = File::new("a", attrs_file(1, "2024-01-01T00:00:00Z"));
        let files = vec![small.clone(), big, small];
        let batches = page(&files, 1024);
        let sizes: Vec<usize> = batches.iter().map(|b| b.len()).collect();
        assert_eq!(sizes, vec![1, 1, 1]);
        assert_eq!(batches[1][0].filename.len(), 5000);
    }

    #[test]
    fn ct_eq_matches_plain_equality() {
        let cases = [
            ("", ""),
            ("pw", "pw"),
            ("pw", "pW"),
            ("pw", "pw2"),
            ("pw2", "pw"),
            ("", "x"),
            ("x", ""),
        ];
        for (a, b) in cases {
            assert_eq!(ct_eq(a.as_bytes(), b.as_bytes()), a == b, "{a:?} vs {b:?}");
        }
    }

    /// A download that dies mid-file restarts once from where it stopped; one
    /// that keeps dying is an error, never a short/empty (EOF) read below the
    /// file's size; a healthy stream still reads to EOF.
    #[tokio::test]
    async fn dead_read_stream_is_not_eof() {
        use crate::serve::read_stream::FakeDownloads;
        let reader = |size: u64| ReadState {
            file_id: "file".into(),
            bucket: String::new(),
            mnemonic: String::new(),
            net_user: String::new(),
            net_pass: String::new(),
            size,
            stream: tokio::sync::Mutex::new(None),
            recent: tokio::sync::Mutex::new(RecentWindow::new(0)),
        };
        let start = |dl: &FakeDownloads, at: u64| {
            let (reader, task, failed) = dl.start(at);
            ReadStream { reader, pos: at, task, failed }
        };

        let dl = FakeDownloads::new(600_000, &[100_000]);
        let rs = reader(600_000);
        let got = rs.read_at_with(0, 600_000, |at| start(&dl, at)).await.unwrap();
        assert_eq!(got, *dl.data);
        assert_eq!(*dl.starts.lock().unwrap(), vec![0, 100_000]);

        let dl = FakeDownloads::new(600_000, &[100_000; 8]);
        let rs = reader(600_000);
        let err = rs.read_at_with(0, 200_000, |at| start(&dl, at)).await.unwrap_err();
        assert!(matches!(err, StatusCode::Failure));
        assert!(rs.read_at_with(100_000, 4096, |at| start(&dl, at)).await.is_err());

        let dl = FakeDownloads::new(300_000, &[]);
        let rs = reader(300_000);
        let got = rs.read_at_with(299_990, 4096, |at| start(&dl, at)).await.unwrap();
        assert_eq!(got, dl.data[299_990..]);
        let got = rs.read_at_with(0, 1000, |at| start(&dl, at)).await.unwrap();
        assert_eq!(got, dl.data[..1000]);
        assert!(rs.read_at_with(300_000, 4096, |at| start(&dl, at)).await.unwrap().is_empty());
    }
}
