mod accounts;
mod auth;
mod backups;
mod commands;
mod compare;
mod drive_ops;
mod du;
mod favorites;
#[cfg(feature = "fuse")]
mod fuse;
mod net_client;
#[cfg(feature = "nfs")]
mod nfs;
mod output;
mod part_file;
mod paths;
mod recents;
mod retry;
mod search;
#[cfg(any(feature = "webdav", feature = "fuse", feature = "smb", feature = "nfs", feature = "sftp"))]
mod serve;
pub(crate) mod session_creds;
#[cfg(feature = "sftp")]
mod sftp;
#[cfg(feature = "self-update")]
mod self_update_cmd;
mod sharing;
#[cfg(feature = "smb")]
mod smb;
#[cfg(feature = "sso")]
mod sso;
mod sync;
mod thumbnail_ops;
mod tree;
mod upload_limit;
mod versions;
#[cfg(feature = "vpn")]
mod vpn;
#[cfg(feature = "webdav")]
mod webdav;
mod workspaces;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(name = "ixr", version, about = "Internxt CLI (Rust port)")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
    /// Output the result as a single JSON object (suppresses progress output).
    #[arg(long, global = true, default_value_t = false)]
    json: bool,
    /// Prevent the CLI from prompting for input; error out instead.
    #[arg(
        short = 'x',
        long = "non-interactive",
        global = true,
        env = "IXR_NONINTERACTIVE",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    non_interactive: bool,
    /// Disable the idle-read timeout on network transfers (uploads/downloads).
    /// Use this if a slow `--stdin` producer or `--stdout` consumer trips a
    /// false timeout on an otherwise-healthy transfer over a slow link.
    /// Connect timeout stays on regardless: a hung connection attempt is
    /// unrelated to transfer speed and should still fail fast.
    #[arg(
        long,
        global = true,
        env = "IXR_NO_TIMEOUTS",
        default_value_t = false,
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_timeout: bool,
}

#[derive(Subcommand)]
// The `Serve` variant carries many protocol-specific flags (more with the
// non-default nfs/sftp features). This enum is parsed once at startup, so the
// size disparity between variants is irrelevant.
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Log in to your Internxt account.
    ///
    /// Alias for `login-sso` when built with the `sso` feature (default, matching
    /// the official CLI's SSO-only `login`), otherwise an alias for `login-legacy`.
    /// Giving any of --email/--password/--twofactor/--twofactortoken always
    /// uses the `login-legacy` (password) flow. Use `login-sso` or
    /// `login-legacy` directly to force a specific flow.
    Login {
        /// SSO: address the browser uses to reach this machine (default 127.0.0.1).
        #[arg(long, env = "IXR_LOGIN_SERVER_HOST")]
        host: Option<String>,
        /// SSO: port for the local callback server (default: a random free port).
        #[arg(long, env = "IXR_LOGIN_SERVER_PORT")]
        port: Option<u16>,
        #[arg(short, long)]
        email: Option<String>,
        #[arg(short, long)]
        password: Option<String>,
        /// The two-factor auth code (TOTP).
        #[arg(short = 'w', long)]
        twofactor: Option<String>,
        /// The TOTP secret token, used to generate a code. Takes priority over --twofactor.
        #[arg(short = 't', long)]
        twofactortoken: Option<String>,
        /// If already logged in as a different account, add this one alongside it
        /// (and switch to it) instead of prompting.
        #[arg(long, conflicts_with = "replace", default_value_t = false)]
        add: bool,
        /// If already logged in as a different account, log it out and replace it
        /// with this one instead of prompting.
        #[arg(long, conflicts_with = "add", default_value_t = false)]
        replace: bool,
    },
    /// Log in with email and password (legacy flow).
    LoginLegacy {
        #[arg(short, long)]
        email: Option<String>,
        #[arg(short, long)]
        password: Option<String>,
        /// The two-factor auth code (TOTP).
        #[arg(short = 'w', long)]
        twofactor: Option<String>,
        /// The TOTP secret token, used to generate a code. Takes priority over --twofactor.
        #[arg(short = 't', long)]
        twofactortoken: Option<String>,
        /// If already logged in as a different account, add this one alongside it
        /// (and switch to it) instead of prompting.
        #[arg(long, conflicts_with = "replace", default_value_t = false)]
        add: bool,
        /// If already logged in as a different account, log it out and replace it
        /// with this one instead of prompting.
        #[arg(long, conflicts_with = "add", default_value_t = false)]
        replace: bool,
    },
    /// Log in via the web-based SSO flow (requires the `sso` feature).
    LoginSso {
        /// Address the browser uses to reach this machine (default 127.0.0.1).
        #[arg(long, env = "IXR_LOGIN_SERVER_HOST")]
        host: Option<String>,
        /// Port for the local callback server (default: a random free port).
        #[arg(long, env = "IXR_LOGIN_SERVER_PORT")]
        port: Option<u16>,
        /// If already logged in as a different account, add this one alongside it
        /// (and switch to it) instead of prompting.
        #[arg(long, conflicts_with = "replace", default_value_t = false)]
        add: bool,
        /// If already logged in as a different account, log it out and replace it
        /// with this one instead of prompting.
        #[arg(long, conflicts_with = "add", default_value_t = false)]
        replace: bool,
    },
    /// Upload a file to Internxt Drive.
    #[command(hide = true)]
    UploadFile(UploadFileArgs),
    /// Upload a folder (recursively) to Internxt Drive.
    #[command(hide = true)]
    UploadFolder(UploadFolderArgs),
    /// Download a file from Internxt Drive by uuid or path.
    #[command(hide = true)]
    DownloadFile(DownloadFileArgs),
    /// Download a folder (recursively) from Internxt Drive.
    #[command(hide = true)]
    DownloadFolder(DownloadFolderArgs),
    /// Log out the current user from the Internxt CLI.
    Logout {
        /// Log out of every stored account instead of just the resolved one.
        #[arg(long, default_value_t = false)]
        all: bool,
    },
    /// Display the current user logged into the Internxt CLI.
    ///
    /// `--json` reports the account's non-secret fields (email, bucket, root
    /// folder, active workspace). The session token, mnemonic, private keys and
    /// network password are left out unless `--show-secrets` is given.
    Whoami {
        /// Include the stored secrets (session token, decrypted mnemonic, private
        /// keys, network credentials) in the `--json` output. Anyone who sees them
        /// has full access to the account and its files.
        #[arg(long, default_value_t = false)]
        show_secrets: bool,
    },
    /// Manage logged-in accounts (see `accounts list` / `accounts switch`).
    ///
    /// New — no official equivalent (the official CLI supports one account at a
    /// time).
    #[command(subcommand)]
    Accounts(AccountsCmd),
    /// Show account usage: plan, used space (drive/backups), space limit and
    /// per-file upload limit.
    #[command(alias = "account", alias = "account-info")]
    Usage,
    /// List the contents of a folder.
    List {
        /// The folder to list: a Drive path (e.g. `/a/b`) or a folder uuid.
        /// Positional alternative to --id/--path; omit for the root folder.
        #[arg(value_name = "FOLDER", conflicts_with_all = ["id", "path"])]
        target: Option<String>,
        /// The folder id to list. Leave empty for the root folder.
        #[arg(short = 'i', long)]
        id: Option<String>,
        /// The folder path to list (e.g. `/a/b`), alternative to --id.
        #[arg(short, long)]
        path: Option<String>,
        /// Display additional information (modified date, size).
        #[arg(short, long, default_value_t = false)]
        extended: bool,
    },
    /// List the most recently modified files across the whole account.
    ///
    /// New — no official equivalent (drive-web has a "Recents" view; the
    /// official CLI doesn't expose it).
    #[command(alias = "recent")]
    Recents {
        /// How many files to list (1-1000, newest first).
        #[arg(
            short,
            long,
            default_value_t = recents::DEFAULT_LIMIT,
            value_parser = clap::value_parser!(u32).range(1..=recents::MAX_LIMIT as i64),
        )]
        limit: u32,
        /// Display additional information (created date, id).
        #[arg(short, long, default_value_t = false)]
        extended: bool,
    },
    /// Show a folder's total size and file count, counted server-side.
    ///
    /// New — no official equivalent. One request answers for the whole
    /// subtree, so this never walks or downloads anything.
    Du {
        /// Folder to measure: a Drive path (e.g. `/Documents`) or a folder
        /// uuid. Omit for the account (or workspace) root.
        folder: Option<String>,
        /// Break the total down by direct subfolder, largest first. Costs one
        /// extra request per subfolder.
        #[arg(short, long, default_value_t = false)]
        children: bool,
        /// Print raw byte counts instead of human-readable sizes.
        #[arg(short, long, default_value_t = false)]
        bytes: bool,
    },
    /// Print a folder's whole subtree as an indented tree.
    ///
    /// Walks the subtree folder by folder (two listings per folder, several
    /// folders at a time), so large subtrees take a while; `--depth` limits
    /// the walk. New — no official equivalent.
    Tree {
        /// The folder to print: a Drive path (e.g. `/Documents/Reports`) or a
        /// folder id (uuid). Defaults to the root folder. A uuid-shaped value
        /// is taken as an id — write a leading `/` to force a path.
        #[arg(value_name = "FOLDER")]
        folder: Option<String>,
        /// Only walk and print this many levels below the starting folder.
        /// Folders at the cut show how many items they hold; nothing below
        /// them is fetched, so the totals cover the levels shown.
        #[arg(short, long, value_name = "N")]
        depth: Option<u32>,
        /// Print folders only, leaving files out of the tree (they still
        /// count towards the totals).
        #[arg(long, default_value_t = false)]
        folders_only: bool,
        /// Display additional information (each file's size).
        #[arg(short, long, default_value_t = false)]
        extended: bool,
        /// Also query the folder-stats endpoint (one extra request) and print
        /// its file count and total size for the whole subtree next to the
        /// tree's own, flagging any disagreement when no `--depth` cut applies.
        /// The stats endpoint estimates for large folders.
        #[arg(long, default_value_t = false)]
        stats: bool,
    },
    /// Fuzzy-search your whole Drive by name, best matches first.
    ///
    /// New — no official equivalent (this is the endpoint behind drive-web's
    /// search box). Workspace-aware: with a workspace active it searches that
    /// workspace's drive.
    #[command(alias = "find")]
    Search(SearchArgs),
    /// Create a folder in your Internxt Drive.
    #[command(hide = true)]
    CreateFolder(CreateFolderArgs),
    /// Move a file into a destination folder.
    #[command(hide = true)]
    MoveFile(MoveFileArgs),
    /// Move a folder into a destination folder.
    #[command(hide = true)]
    MoveFolder(MoveFolderArgs),
    /// Rename a file.
    #[command(hide = true)]
    RenameFile(RenameFileArgs),
    /// Rename a folder.
    #[command(hide = true)]
    RenameFolder(RenameFolderArgs),
    /// Move a file to the trash.
    #[command(hide = true)]
    TrashFile(TrashFileArgs),
    /// Move a folder to the trash.
    #[command(hide = true)]
    TrashFolder(TrashFolderArgs),
    /// List the contents of the trash.
    #[command(hide = true)]
    TrashList(TrashListArgs),
    /// Restore a trashed file into a destination folder.
    #[command(hide = true)]
    TrashRestoreFile(TrashRestoreFileArgs),
    /// Restore a trashed folder into a destination folder.
    #[command(hide = true)]
    TrashRestoreFolder(TrashRestoreFolderArgs),
    /// Empty the trash permanently. This action cannot be undone.
    #[command(hide = true)]
    TrashClear(TrashClearArgs),
    /// Permanently delete a file. This action cannot be undone.
    #[command(hide = true)]
    DeletePermanentlyFile(DeletePermanentlyFileArgs),
    /// Permanently delete a folder. This action cannot be undone.
    #[command(hide = true)]
    DeletePermanentlyFolder(DeletePermanentlyFolderArgs),
    /// Move a file to the trash (or permanently delete with --permanent).
    #[command(hide = true)]
    DeleteFile(DeleteFileArgs),
    /// Move a folder to the trash (or permanently delete with --permanent).
    #[command(hide = true)]
    DeleteFolder(DeleteFolderArgs),
    /// List the workspaces you belong to.
    #[command(hide = true)]
    WorkspacesList(WorkspacesListArgs),
    /// Set the active workspace for subsequent commands.
    #[command(hide = true)]
    WorkspacesUse(WorkspacesUseArgs),
    /// Unset the active workspace (operate within your personal drive space).
    #[command(hide = true)]
    WorkspacesUnset,
    /// One-way sync: make a remote Drive folder match a local folder (push).
    #[command(hide = true)]
    SyncUp {
        /// The local directory to sync from.
        #[arg(short, long)]
        local: String,
        /// The remote folder uuid to sync into. Leave empty for the root folder.
        #[arg(short, long)]
        remote: Option<String>,
        /// The remote folder path to sync into (e.g. `/a/b`), alternative to --remote.
        #[arg(long)]
        remote_path: Option<String>,
        /// Delete remote files not present locally. Optional value: `trash`
        /// (default) or `permanent`.
        #[arg(long, num_args = 0..=1, default_missing_value = "default")]
        delete: Option<String>,
        /// Print the planned actions without transferring anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Skip empty (0-byte) files instead of uploading them. Internxt
        /// rejects empty files on free/legacy plans (HTTP 402); use this to
        /// avoid those failures instead of seeing them reported.
        #[arg(long, default_value_t = false)]
        exclude_empty_files: bool,
        #[command(flatten)]
        limit: upload_limit::UploadLimitArgs,
    },
    /// Serve your Internxt Drive over one or more protocols (runs until Ctrl-C).
    ///
    /// Protocols are given as a comma-separated list, e.g. `serve webdav` or
    /// `serve webdav,fuse`. All selected backends share one credential holder,
    /// one folder cache and one global upload limit. Shared knobs are bare flags
    /// (`--cache-ttl`, `--folder-uuid`, `--delete-permanently`, `--spool`,
    /// `--spool-dir`, `--max-concurrent-uploads`, `--read-only`); protocol
    /// specific knobs are prefixed (`--webdav-port`, `--fuse-mountpoint`, …).
    #[cfg(any(feature = "webdav", feature = "fuse", feature = "smb", feature = "nfs", feature = "sftp"))]
    Serve {
        /// Comma-separated protocols to serve (known: webdav, fuse, smb, nfs, sftp).
        #[arg(value_name = "PROTOCOLS")]
        protocols: String,

        // ---- shared ----
        /// Drive folder uuid to expose as the root of every backend. Omit for
        /// the account / workspace root. Mutually exclusive with --path.
        #[arg(short = 'i', long)]
        folder_uuid: Option<String>,
        /// Drive path to expose as the root of every backend, alternative to
        /// --folder-uuid. Also accepts the virtual `//` (drive + backups) and
        /// `//backups` (backup devices) groupings — read-only: writes under
        /// either are rejected on every backend.
        #[arg(short = 'p', long)]
        path: Option<String>,
        /// Cache folder listings for this many seconds (also the FUSE kernel
        /// attr/entry TTL). Shared by all backends. Matches rclone's own
        /// `--dir-cache-time` default (300s/5min): a short TTL can expire
        /// mid-traversal on a deep path or a folder with hundreds of
        /// entries (each level/page is a network round trip), forcing a
        /// redundant re-fetch of ancestors that were only just resolved.
        #[arg(long, default_value_t = 300)]
        cache_ttl: u64,
        /// Disable caching (same as --cache-ttl 0).
        #[arg(long, default_value_t = false)]
        no_cache: bool,
        /// Bytes of trailing-stream retention on the read path, shared by
        /// FUSE/SMB/NFS/SFTP (WebDAV's GET is one-shot per request and doesn't
        /// use this). Lets a small backward/forward re-read (e.g. a media
        /// player re-visiting a container-index box during MP4/MKV parsing)
        /// be served from memory instead of restarting the download stream
        /// (a fresh network round trip). 0 disables it entirely.
        #[arg(long, default_value_t = crate::serve::recent_window::DEFAULT_RECENT_WINDOW)]
        recent_window: u64,
        /// Delete files permanently instead of moving them to trash.
        #[arg(short = 'd', long, default_value_t = false)]
        delete_permanently: bool,
        /// Spool each upload body to a temp file before uploading (WebDAV PUT;
        /// FUSE writes always spool). More robust for concurrent/slow clients.
        #[arg(long, default_value_t = false)]
        spool: bool,
        /// Directory for spool temp files (default: system temp dir).
        #[arg(long)]
        spool_dir: Option<String>,
        /// Max uploads transferring at once, across all backends (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        max_concurrent_uploads: usize,
        /// Serve read-only: reject all writes/mutations on every backend.
        #[arg(long, default_value_t = false)]
        read_only: bool,
        /// Verbose: log every per-operation request across all backends. Without
        /// it, only errors/warnings are printed.
        #[arg(short = 'v', long, default_value_t = false)]
        verbose: bool,
        #[command(flatten)]
        limit: upload_limit::UploadLimitArgs,

        // ---- webdav ----
        /// WebDAV: host to bind (and advertise). 0.0.0.0 accepts LAN clients.
        #[cfg(feature = "webdav")]
        #[arg(long, default_value = "127.0.0.1")]
        webdav_host: String,
        /// WebDAV: port to listen on.
        #[cfg(feature = "webdav")]
        #[arg(long, default_value_t = 3005)]
        webdav_port: u16,
        /// WebDAV: serve over HTTPS instead of plain HTTP.
        #[cfg(feature = "webdav")]
        #[arg(long, default_value_t = false)]
        webdav_https: bool,
        /// WebDAV: TLS certificate (PEM). With --webdav-https and no cert, a
        /// self-signed cert is generated.
        #[cfg(feature = "webdav")]
        #[arg(long, requires = "webdav_https")]
        webdav_cert: Option<String>,
        /// WebDAV: TLS private key (PEM). Required alongside --webdav-cert.
        #[cfg(feature = "webdav")]
        #[arg(long, requires = "webdav_cert")]
        webdav_key: Option<String>,
        /// WebDAV: server request timeout in minutes (0 = none).
        #[cfg(feature = "webdav")]
        #[arg(long, default_value_t = 60)]
        webdav_timeout: u64,
        /// WebDAV: auto-create missing parent folders on PUT / MKCOL.
        #[cfg(feature = "webdav")]
        #[arg(long, default_value_t = false)]
        webdav_create_full_path: bool,
        /// WebDAV: require HTTP Basic auth (needs --webdav-username/--webdav-password).
        #[cfg(feature = "webdav")]
        #[arg(long, default_value_t = false)]
        webdav_custom_auth: bool,
        /// WebDAV: username for --webdav-custom-auth.
        #[cfg(feature = "webdav")]
        #[arg(long)]
        webdav_username: Option<String>,
        /// WebDAV: password for --webdav-custom-auth.
        #[cfg(feature = "webdav")]
        #[arg(long)]
        webdav_password: Option<String>,

        // ---- fuse ----
        /// FUSE: mount target, required when `fuse` is served (a directory on
        /// Unix; a drive letter like `X:` or a directory on Windows).
        #[cfg(feature = "fuse")]
        #[arg(long, value_name = "MOUNTPOINT")]
        fuse_mountpoint: Option<String>,
        /// FUSE: allow other users (and root) to access the mount (needs
        /// user_allow_other in /etc/fuse.conf on Linux). Unix only — no
        /// WinFSP equivalent.
        #[cfg(all(unix, feature = "fuse"))]
        #[arg(long, default_value_t = false)]
        fuse_allow_other: bool,

        // ---- smb ----
        /// SMB: host to bind (and advertise). 0.0.0.0 accepts LAN clients.
        #[cfg(feature = "smb")]
        #[arg(long, default_value = "127.0.0.1")]
        smb_host: String,
        /// SMB: TCP port. The well-known SMB port 445 needs root/admin; the
        /// default is an unprivileged port.
        #[cfg(feature = "smb")]
        #[arg(long, default_value_t = 4445)]
        smb_port: u16,
        /// SMB: exported share name (`\\host\<share>`).
        #[cfg(feature = "smb")]
        #[arg(long, default_value = "internxt")]
        smb_share: String,
        /// SMB: require authentication as this user (with --smb-password).
        #[cfg(feature = "smb")]
        #[arg(long, default_value = "internxt")]
        smb_username: String,
        /// SMB: password required from clients. Omit for an anonymous (guest)
        /// share — most SMB clients (Windows especially) refuse anonymous, so a
        /// password is recommended.
        #[cfg(feature = "smb")]
        #[arg(long)]
        smb_password: Option<String>,

        // ---- nfs ----
        /// NFS: host to bind (and advertise). 0.0.0.0 accepts LAN clients.
        #[cfg(feature = "nfs")]
        #[arg(long, default_value = "127.0.0.1")]
        nfs_host: String,
        /// NFS: TCP port. The well-known NFS port 2049 needs root/admin; the
        /// default is an unprivileged port (mount with `-o port=...,mountport=...`).
        #[cfg(feature = "nfs")]
        #[arg(long, default_value_t = 12049)]
        nfs_port: u16,

        // ---- sftp ----
        /// SFTP: host to bind (and advertise). 0.0.0.0 accepts LAN clients.
        #[cfg(feature = "sftp")]
        #[arg(long, default_value = "127.0.0.1")]
        sftp_host: String,
        /// SFTP: TCP port. The well-known SSH port 22 needs root/admin; the
        /// default is an unprivileged port (connect with `sftp -P <port> ...`).
        #[cfg(feature = "sftp")]
        #[arg(long, default_value_t = 2022)]
        sftp_port: u16,
        /// SFTP: username required from clients.
        #[cfg(feature = "sftp")]
        #[arg(long, default_value = "internxt")]
        sftp_username: String,
        /// SFTP: password required from clients. Omit to accept any password
        /// (the username is still required) — only allowed when --sftp-host is
        /// a loopback address; any other bind refuses to start without one.
        #[cfg(feature = "sftp")]
        #[arg(long)]
        sftp_password: Option<String>,
        /// SFTP: path to an SSH host private key (OpenSSH/PEM). Omit to generate
        /// an ephemeral key on each start (clients will see a changed host key).
        #[cfg(feature = "sftp")]
        #[arg(long, value_name = "PATH")]
        sftp_host_key: Option<String>,
    },
    /// Mount your Internxt Drive as a local filesystem via FUSE/WinFSP (runs
    /// until Ctrl-C).
    ///
    /// Requires a driver at runtime: fuse3 on Linux, macFUSE on macOS,
    /// fusefs-libs3 on FreeBSD, WinFsp on Windows (see README § FUSE/WinFSP
    /// mount support). Full read-write: writes buffer to a temp file and
    /// upload in full when the file is closed.
    #[cfg(feature = "fuse")]
    Mount {
        /// Mount target: must already exist. A directory on Unix; a drive
        /// letter like `X:` or a directory on Windows.
        #[arg(value_name = "MOUNTPOINT")]
        mountpoint: String,
        /// Drive folder uuid to expose as the mount root. Omit for the drive
        /// root. Mutually exclusive with --path.
        #[arg(short = 'i', long)]
        folder_uuid: Option<String>,
        /// Drive path to expose as the mount root, alternative to
        /// --folder-uuid. Also accepts the virtual `//` (drive + backups) and
        /// `//backups` (backup devices) groupings — read-only: writes under
        /// either are rejected.
        #[arg(short = 'p', long)]
        path: Option<String>,
        /// Cache folder listings + kernel attributes for this many seconds.
        /// Matches rclone's own `--dir-cache-time` default (300s/5min): a
        /// short TTL can expire mid-traversal on a deep path or a folder
        /// with hundreds of entries (each level/page is a network round
        /// trip), forcing a redundant re-fetch of ancestors that were only
        /// just resolved.
        #[arg(long, default_value_t = 300)]
        cache_ttl: u64,
        /// Disable caching (same as --cache-ttl 0; always live, slower).
        #[arg(long, default_value_t = false)]
        no_cache: bool,
        /// Bytes of trailing-stream retention on the read path. Lets a small
        /// backward/forward re-read (e.g. a media player re-visiting a
        /// container-index box during MP4/MKV parsing) be served from memory
        /// instead of restarting the download stream (a fresh network round
        /// trip). 0 disables it entirely.
        #[arg(long, default_value_t = crate::serve::recent_window::DEFAULT_RECENT_WINDOW)]
        recent_window: u64,
        /// Delete files permanently instead of moving them to trash.
        #[arg(short = 'd', long, default_value_t = false)]
        delete_permanently: bool,
        /// Directory for per-write temp buffers (default: system temp dir).
        #[arg(long)]
        spool_dir: Option<String>,
        /// Max file uploads transferring at once (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        max_concurrent_uploads: usize,
        /// Mount read-only (reject all writes/mutations).
        #[arg(long, default_value_t = false)]
        read_only: bool,
        /// Allow other users (and root) to access the mount (needs
        /// user_allow_other in /etc/fuse.conf on Linux). Unix only — no
        /// WinFSP equivalent.
        #[cfg(unix)]
        #[arg(long, default_value_t = false)]
        allow_other: bool,
        /// Verbose: log every per-operation request. Without it, only
        /// errors/warnings are printed.
        #[arg(short = 'v', long, default_value_t = false)]
        verbose: bool,
        #[command(flatten)]
        limit: upload_limit::UploadLimitArgs,
    },
    /// One-way sync: make a local folder match a remote Drive folder (pull).
    #[command(hide = true)]
    SyncDown {
        /// The local directory to sync into.
        #[arg(short, long)]
        local: String,
        /// The remote folder uuid to sync from. Leave empty for the root folder.
        #[arg(short, long)]
        remote: Option<String>,
        /// The remote folder path to sync from (e.g. `/a/b`), alternative to --remote.
        #[arg(long)]
        remote_path: Option<String>,
        /// Delete local files not present remotely. Optional value: `remove`
        /// (default; OS trash not yet supported).
        #[arg(long, num_args = 0..=1, default_missing_value = "default")]
        delete: Option<String>,
        /// Print the planned actions without transferring anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Print the uuid of the Drive file/folder at a given path.
    #[command(alias = "get-id")]
    IdFromPath {
        /// The Drive path (e.g. `/a/b/file.txt` or `/a/b`). Positional
        /// alternative to --path.
        #[arg(value_name = "PATH", conflicts_with = "path")]
        target: Option<String>,
        /// The Drive path (e.g. `/a/b/file.txt` or `/a/b`).
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Print the full Drive path of a file/folder given its uuid.
    #[command(alias = "get-path")]
    PathFromId {
        /// The uuid of the file or folder. Positional alternative to --id.
        #[arg(value_name = "ID", conflicts_with = "id")]
        target: Option<String>,
        /// The uuid of the file or folder.
        #[arg(short, long)]
        id: Option<String>,
    },
    /// Manage a file's thumbnail: generate, upload a custom one, or download it.
    #[command(subcommand, alias = "thumbnails")]
    Thumbnail(ThumbnailCmd),
    /// Browse a file's version history (see `versions list|restore|delete`).
    ///
    /// New — no official equivalent (the official CLI has no versions command;
    /// version history is a drive-web feature). Versions are created
    /// server-side, so an empty history is normal — see `usage` for whether
    /// your plan keeps versions at all.
    #[command(subcommand, alias = "version")]
    Versions(VersionsCmd),

    // ---- space-form topic groups ----
    //
    // These are the primary, documented command surface (`upload file`, `trash
    // folder`, `workspaces use`, ...). The flat hyphenated variants above (e.g.
    // `UploadFile`, `TrashFolder`) are kept only as hidden compatibility
    // aliases — they still parse (matches the official oclif-based CLI, which
    // accepts both `upload-file` and `upload file`), but are hidden from
    // `--help` to keep the top-level command list short. Use `help-all` to see
    // every hidden alias. `login-legacy`/`login-sso`/`id-from-path`/
    // `path-from-id` have no natural resource group and stay flat-only.
    /// Upload a file or folder (see `upload file` / `upload folder`).
    #[command(subcommand)]
    Upload(UploadCmd),
    /// Download a file or folder (see `download file` / `download folder`).
    #[command(subcommand)]
    Download(DownloadCmd),
    /// Create a folder (see `create folder`).
    #[command(subcommand)]
    Create(CreateCmd),
    /// Move a file or folder (see `move file` / `move folder`).
    #[command(subcommand)]
    Move(MoveCmd),
    /// Rename a file or folder (see `rename file` / `rename folder`).
    #[command(subcommand)]
    Rename(RenameCmd),
    /// Manage the trash (see `trash file|folder|list|clear|restore`).
    #[command(subcommand)]
    Trash(TrashCmd),
    /// Delete a file or folder (see `delete file|folder`, `delete permanently file|folder`).
    #[command(subcommand)]
    Delete(DeleteCmd),
    /// Manage workspaces (see `workspaces list|use|unset`, and the read-only
    /// admin views `workspaces info|members|teams|usage|invitations`, which have
    /// no official equivalent).
    #[command(subcommand)]
    Workspaces(WorkspacesCmd),
    /// One-way sync (see `sync up` / `sync down`).
    #[command(subcommand)]
    Sync(SyncCmd),
    /// Compare a local file/folder against its remote Drive counterpart (see
    /// `compare file` / `compare folder`). New — no official equivalent.
    #[command(subcommand)]
    Compare(CompareCmd),
    /// Manage backup devices and what's backed up to them (see `backups
    /// devices list|rename|delete`, `backups list`, `backups download`). New
    /// — no official equivalent (backups are desktop-app-only there; the
    /// continuous watch-local-folders-and-upload daemon itself isn't ported,
    /// only managing devices and browsing/downloading what's already
    /// backed up).
    #[command(subcommand)]
    Backups(BackupsCmd),
    /// Inspect and revoke sharing.
    ///
    /// See `shared list|info|invites|roles|domains|revoke`. New — no official
    /// CLI equivalent (sharing lives in the web app). Read-only apart from
    /// `revoke`: *creating* a share needs key wrapping the engine doesn't
    /// implement yet.
    #[command(subcommand)]
    Shared(SharedCmd),
    /// Manage favorites (see `favorites list|add|remove`).
    ///
    /// New — no official CLI equivalent (favorites are a drive-web feature).
    #[command(subcommand, aliases = ["favourites", "fav"])]
    Favorites(FavoritesCmd),
    /// Internxt VPN: list available locations, or run a local proxy that
    /// tunnels through it (see `vpn locations`, `vpn proxy`). New — no
    /// official CLI equivalent (the VPN otherwise ships as a browser
    /// extension only).
    #[cfg(feature = "vpn")]
    #[command(subcommand)]
    Vpn(VpnCmd),
    /// Show every command, including hidden compatibility aliases for the
    /// flat/hyphenated names (e.g. `upload-file`).
    HelpAll,
    /// Update this binary to the latest GitHub release in place.
    ///
    /// Only meaningful for the standalone binary distribution. If `ixr` was
    /// installed via a package manager (AUR, `cargo install`, Docker), use
    /// that instead — this will fight it for ownership of the file.
    #[cfg(feature = "self-update")]
    Update {
        /// Only check whether a newer release exists; don't install it.
        #[arg(long, default_value_t = false)]
        check: bool,
        /// Install without prompting for confirmation.
        #[arg(short = 'y', long, default_value_t = false)]
        yes: bool,
        /// Consider pre-releases too. By default only stable releases are
        /// considered.
        #[arg(long, default_value_t = false)]
        pre_release: bool,
        /// Only consider releases within the current minor version (patch
        /// bumps only, e.g. 0.2.0 -> 0.2.1). By default the true latest
        /// release is targeted regardless of how big the jump is.
        #[arg(long, default_value_t = false, conflicts_with = "version")]
        patch_only: bool,
        /// Install this exact version instead of the latest (accepts with or
        /// without a leading `v`). Can also downgrade.
        #[arg(long, value_name = "VERSION")]
        version: Option<String>,
    },
}

#[derive(clap::Args)]
struct UploadFileArgs {
    /// Path to the file. Omit when using --stdin.
    #[arg(short, long)]
    file: Option<String>,
    /// Destination folder uuid. Leave empty for root.
    #[arg(short = 'i', long)]
    destination: Option<String>,
    /// Destination folder path (e.g. `/a/b`), alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
    /// Read the file body from stdin instead of --file. Requires --name.
    #[arg(long, default_value_t = false)]
    stdin: bool,
    /// Drive filename (with extension) for the uploaded file. Required with --stdin;
    /// with --file, overrides the name/extension taken from the source path.
    #[arg(short, long)]
    name: Option<String>,
    /// Exact byte length of stdin. If given, streams directly; otherwise stdin is
    /// spooled to a temp file to learn its size.
    #[arg(short = 's', long)]
    size: Option<u64>,
    /// Overwrite the file if a file with the same name already exists in the
    /// destination folder, instead of failing on the name clash.
    /// The existing entry keeps its uuid, except when the new content is empty
    /// (an empty file can't replace content in place, so it is recreated).
    #[arg(short = 'o', long, default_value_t = false)]
    overwrite: bool,
    #[command(flatten)]
    limit: upload_limit::UploadLimitArgs,
}

#[derive(clap::Args)]
struct UploadFolderArgs {
    /// The path to the folder on your system.
    #[arg(short, long)]
    folder: Option<String>,
    /// Destination folder id. Leave empty for the root folder.
    #[arg(short = 'i', long)]
    destination: Option<String>,
    /// Destination folder path (e.g. `/a/b`), alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
    /// Skip empty (0-byte) files instead of uploading them. Internxt rejects
    /// empty files on free/legacy plans (HTTP 402); use this to avoid those
    /// failures instead of seeing them reported.
    #[arg(long, default_value_t = false)]
    exclude_empty_files: bool,
    /// Replace files that already exist at their destination instead of
    /// failing on the name clash. The collision check is batched:
    /// one request per destination folder, before any transfer starts.
    #[arg(short, long, default_value_t = false)]
    overwrite: bool,
    #[command(flatten)]
    limit: upload_limit::UploadLimitArgs,
}

#[derive(Subcommand)]
enum UploadCmd {
    /// Upload a file to Internxt Drive.
    File(UploadFileArgs),
    /// Upload a folder (recursively) to Internxt Drive.
    Folder(UploadFolderArgs),
}

#[derive(clap::Args)]
struct DownloadFileArgs {
    /// The file to download: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The uuid of the file to download.
    #[arg(short, long)]
    id: Option<String>,
    /// The Drive path of the file (e.g. `/a/b/file.txt`), alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    #[arg(short, long)]
    directory: Option<String>,
    #[arg(short, long, default_value_t = false)]
    overwrite: bool,
    /// Write the decrypted bytes to stdout instead of a file (status goes to stderr).
    #[arg(long, default_value_t = false)]
    stdout: bool,
    /// Write directly to the destination path instead of a temp file + rename.
    /// Restores the old behavior: faster/simpler, but an interrupted download
    /// (network drop, Ctrl-C) can leave a truncated file at the destination path.
    #[arg(long, default_value_t = false)]
    legacy_write: bool,
}

#[derive(clap::Args)]
struct DownloadFolderArgs {
    /// The folder to download: a Drive path (e.g. `/a/b`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FOLDER", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The uuid of the folder to download.
    #[arg(short, long)]
    id: Option<String>,
    /// The Drive path of the folder (e.g. `/a/b`), alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Local directory to download into (a subfolder named after the Drive
    /// folder is created inside it). Defaults to the current directory.
    #[arg(short, long)]
    directory: Option<String>,
    /// Overwrite/merge into an already-existing destination folder.
    #[arg(short, long, default_value_t = false)]
    overwrite: bool,
}

#[derive(Subcommand)]
enum DownloadCmd {
    /// Download a file from Internxt Drive by uuid or path.
    File(DownloadFileArgs),
    /// Download a folder (recursively) from Internxt Drive.
    Folder(DownloadFolderArgs),
}

#[derive(clap::Args)]
struct CompareFileArgs {
    /// Path to the local file to compare.
    #[arg(short, long)]
    local: String,
    /// The uuid of the remote file to compare against.
    #[arg(short, long)]
    id: Option<String>,
    /// The Drive path of the remote file (e.g. `/a/b/file.txt`), alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Only compare metadata (size, and modification time with
    /// --check-modified) — never read or stream the file content.
    #[arg(long, default_value_t = false)]
    metadata_only: bool,
    /// Also require the modification time to match (local FS mtime vs remote
    /// modificationTime, ±2s tolerance). Off by default: content equality
    /// alone is what "identical" means unless this is set.
    #[arg(long, default_value_t = false)]
    check_modified: bool,
}

#[derive(clap::Args)]
struct CompareFolderArgs {
    /// Path to the local folder to compare.
    #[arg(short, long)]
    local: String,
    /// The uuid of the remote folder to compare against. Leave empty for the
    /// root folder.
    #[arg(short, long)]
    id: Option<String>,
    /// The Drive path of the remote folder (e.g. `/a/b`), alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Only compare metadata (size, and modification time with
    /// --check-modified) — never read or stream file content.
    #[arg(long, default_value_t = false)]
    metadata_only: bool,
    /// Also require each file's modification time to match (±2s tolerance).
    #[arg(long, default_value_t = false)]
    check_modified: bool,
    /// Don't stop at the first difference — compare every file/folder and
    /// list every difference found.
    #[arg(long, default_value_t = false)]
    list: bool,
}

#[derive(Subcommand)]
enum CompareCmd {
    /// Compare a local file against a remote Drive file.
    File(CompareFileArgs),
    /// Compare a local folder against a remote Drive folder (recursive).
    Folder(CompareFolderArgs),
}

#[derive(clap::Args)]
struct BackupsDevicesListArgs {
    /// Display additional information (created at, status).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
    /// Include removed devices too (hidden by default).
    #[arg(long, default_value_t = false)]
    all: bool,
}

#[derive(clap::Args)]
struct BackupsDevicesCreateArgs {
    /// The name for the new backup device.
    #[arg(short, long)]
    name: Option<String>,
}

#[derive(clap::Args)]
struct BackupsDevicesRenameArgs {
    /// The backup device id (uuid) or name (see `backups devices list`).
    #[arg(value_name = "DEVICE")]
    device: String,
    /// The new name for the device.
    #[arg(short, long)]
    name: Option<String>,
}

#[derive(clap::Args)]
struct BackupsDevicesDeleteArgs {
    /// The backup device id (uuid) or name (see `backups devices list`).
    #[arg(value_name = "DEVICE")]
    device: String,
    /// Delete without confirmation. Unlike Drive files/folders, backups have
    /// no trash — this action cannot be undone.
    #[arg(short, long, default_value_t = false)]
    force: bool,
}

#[derive(Subcommand)]
enum BackupsDevicesCmd {
    /// List your backup devices.
    List(BackupsDevicesListArgs),
    /// Create a backup device (a new device-as-folder registration). Useful
    /// for scripted/headless uploads that want to show up as a device in the
    /// desktop/mobile Backups UI without running the desktop app.
    Create(BackupsDevicesCreateArgs),
    /// Rename a backup device.
    Rename(BackupsDevicesRenameArgs),
    /// Delete a backup device and everything backed up to it. This action cannot be undone.
    Delete(BackupsDevicesDeleteArgs),
}

#[derive(clap::Args)]
struct BackupsListArgs {
    /// The backup device id (uuid) or name (see `backups devices list`).
    #[arg(value_name = "DEVICE")]
    device: String,
    /// A subfolder path inside the device's backup, e.g. `Documents/notes`. Defaults to the device root.
    #[arg(short, long)]
    path: Option<String>,
    /// Display additional information (modified date, size).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[derive(clap::Args)]
struct BackupsDownloadArgs {
    /// The backup device id (uuid) or name (see `backups devices list`).
    #[arg(value_name = "DEVICE")]
    device: String,
    /// A subfolder path inside the device's backup, e.g. `Documents/notes`. Defaults to the device root.
    #[arg(short, long)]
    path: Option<String>,
    /// Local directory to download into (a subfolder named after the
    /// device's backup folder, or the last path segment, is created inside
    /// it). Defaults to the current directory.
    #[arg(short, long)]
    directory: Option<String>,
    /// Overwrite/merge into an already-existing destination folder.
    #[arg(short, long, default_value_t = false)]
    overwrite: bool,
}

#[derive(clap::Args)]
struct BackupsGetIdArgs {
    /// The backup device id (uuid) or name (see `backups devices list`).
    #[arg(value_name = "DEVICE")]
    device: String,
    /// A file/subfolder path inside the device's backup, e.g. `Documents/notes`. Defaults to the device root.
    #[arg(short, long)]
    path: Option<String>,
}

#[derive(Subcommand)]
enum BackupsCmd {
    /// Manage backup devices (see `backups devices list|rename|delete`).
    #[command(subcommand)]
    Devices(BackupsDevicesCmd),
    /// List what's backed up to a device.
    List(BackupsListArgs),
    /// Download everything backed up to a device.
    Download(BackupsDownloadArgs),
    /// Print the uuid of a device (or a file/folder inside it) — for
    /// chaining into other id-based commands, e.g. `mount --folder-uuid`.
    GetId(BackupsGetIdArgs),
}

#[derive(clap::Args)]
struct SharedListArgs {
    /// List only the folders other people shared with you (inbound). Folders
    /// only — the endpoint behind it has no file equivalent.
    #[arg(long, default_value_t = false, conflicts_with = "by_me")]
    with_me: bool,
    /// List only the folders you shared out (outbound). Folders only, as above.
    #[arg(long, default_value_t = false)]
    by_me: bool,
    /// Page to fetch (0-based).
    #[arg(long, default_value_t = 0)]
    page: u32,
    /// Items per page.
    #[arg(long, default_value_t = 50)]
    per_page: u32,
    /// Sort order, as `field:DIRECTION` (e.g. `createdAt:ASC`, `views:DESC`).
    /// Ignored with --with-me/--by-me: their endpoints don't take it.
    #[arg(long, default_value = "createdAt:DESC")]
    order_by: String,
    /// Display additional information (uuid).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[derive(clap::Args)]
struct SharedItemArgs {
    /// The file or folder: a Drive path (e.g. `/Docs/report.pdf`) or its
    /// uuid. A value shaped exactly like a uuid is taken as one; write it as
    /// a path (`/that-name`) if a Drive item is genuinely named that way.
    #[arg(value_name = "ITEM")]
    item: String,
    /// Whether ITEM is a file or a folder. Only saves the extra lookup that
    /// works this out when ITEM is a uuid.
    #[arg(short = 't', long = "type", value_parser = ["file", "folder"])]
    item_type: Option<String>,
}

#[derive(clap::Args)]
struct SharedInvitesArgs {
    /// Maximum invitations to return. The endpoint only accepts 1-25.
    #[arg(long, default_value_t = 25)]
    limit: u32,
    /// Invitations to skip.
    #[arg(long, default_value_t = 0)]
    offset: u32,
}

#[derive(Subcommand)]
enum SharedCmd {
    /// List shared items — everything visible to you by default, or one
    /// direction with --by-me / --with-me.
    List(SharedListArgs),
    /// Show how one file or folder is shared, and who has been invited to it.
    Info(SharedItemArgs),
    /// List the sharing invitations waiting for you.
    Invites(SharedInvitesArgs),
    /// List the roles a share recipient can be given.
    Roles,
    /// List the domains public share links are served from.
    Domains,
    /// Stop sharing a file or folder.
    Revoke(SharedItemArgs),
}

#[derive(clap::Args)]
struct FavoritesListArgs {
    /// List only favorited files, or only favorited folders. The endpoint
    /// answers for one kind per call, so omitting this costs two requests
    /// (one page of each).
    #[arg(short = 't', long = "type", value_name = "KIND", value_parser = ["file", "folder"])]
    item_type: Option<String>,
    /// Items per page, applied to each kind separately.
    #[arg(short, long, default_value_t = favorites::DEFAULT_LIMIT)]
    limit: u32,
    /// Items to skip, applied to each kind separately.
    #[arg(short, long, default_value_t = 0)]
    offset: u32,
    /// Field to sort by (`name`/`plainName`, `modified`/`updatedAt`, `uuid`).
    /// Left to the backend's default when omitted.
    #[arg(
        short,
        long,
        value_name = "FIELD",
        value_parser = ["name", "plainName", "modified", "updatedAt", "uuid"],
        ignore_case = true,
    )]
    sort: Option<String>,
    /// Sort direction. Left to the backend's default when omitted.
    #[arg(long, value_parser = ["asc", "desc"], ignore_case = true)]
    order: Option<String>,
    /// Display additional information (uuid).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[derive(clap::Args)]
struct FavoritesItemArgs {
    /// The file or folder: a Drive path (e.g. `/Docs/report.pdf`) or its
    /// uuid. A value shaped exactly like a uuid is taken as one; write it as
    /// a path (`/that-name`) if a Drive item is genuinely named that way.
    #[arg(value_name = "ITEM")]
    item: String,
    /// Whether ITEM is a file or a folder. Only saves the extra lookup that
    /// works this out when ITEM is a uuid.
    #[arg(short = 't', long = "type", value_parser = ["file", "folder"])]
    item_type: Option<String>,
}

#[derive(Subcommand)]
enum FavoritesCmd {
    /// List your favorited files and folders.
    List(FavoritesListArgs),
    /// Mark a file or folder as a favorite.
    #[command(alias = "mark")]
    Add(FavoritesItemArgs),
    /// Drop a file or folder from your favorites.
    #[command(aliases = ["rm", "unmark"])]
    Remove(FavoritesItemArgs),
}

#[derive(clap::Args)]
struct SearchArgs {
    /// What to search for — matched fuzzily against item names.
    #[arg(value_name = "QUERY")]
    query: String,
    /// Restrict to these file extensions (`--type pdf,jpg`, or repeated).
    /// Extensions OR together; the reserved value `folder` also includes
    /// folders in the results.
    #[arg(short = 't', long = "type", value_name = "EXT", value_delimiter = ',')]
    types: Vec<String>,
    /// Only files at least this big, e.g. `500K`, `5GB`, or raw bytes.
    /// Excludes folders, which have no size.
    #[arg(long, value_name = "SIZE")]
    min_size: Option<String>,
    /// Only files at most this big, e.g. `500K`, `5GB`, or raw bytes.
    /// Excludes folders, which have no size.
    #[arg(long, value_name = "SIZE")]
    max_size: Option<String>,
    /// Only items modified after this point: `2026-01-02`, `2026-01-02 15:04`
    /// or a full `2026-01-02T15:04:05Z`. A value with no timezone is UTC.
    #[arg(long, value_name = "WHEN")]
    modified_after: Option<String>,
    /// Only items modified before this point (same formats as
    /// --modified-after).
    #[arg(long, value_name = "WHEN")]
    modified_before: Option<String>,
    /// Hits to skip. The page size is the backend's, not ours to set.
    #[arg(long, value_name = "N")]
    offset: Option<u32>,
    /// Display additional information (match score and uuid).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[cfg(feature = "vpn")]
#[derive(clap::Args)]
struct VpnProxyArgs {
    /// Comma-separated local listeners to run (known: https, socks5), e.g.
    /// `vpn proxy https` or `vpn proxy https,socks5`.
    #[arg(value_name = "PROTOCOLS")]
    protocols: String,
    /// VPN location to use (see `vpn locations` for what your plan allows).
    #[arg(short = 'l', long, default_value = "FR")]
    location: String,
    /// HTTP(S): host to bind.
    #[arg(long, default_value = "127.0.0.1")]
    https_host: String,
    /// HTTP(S): port to listen on.
    #[arg(long, default_value_t = 1080)]
    https_port: u16,
    /// SOCKS5: host to bind.
    #[arg(long, default_value = "127.0.0.1")]
    socks5_host: String,
    /// SOCKS5: port to listen on.
    #[arg(long, default_value_t = 1081)]
    socks5_port: u16,
    /// Verbose: log every accepted connection's destination (never payload
    /// bytes).
    #[arg(short = 'v', long, default_value_t = false)]
    verbose: bool,
}

#[cfg(feature = "vpn")]
#[derive(Subcommand)]
enum VpnCmd {
    /// List VPN locations available on your current plan.
    Locations,
    /// Run a local HTTP(S) and/or SOCKS5 proxy that tunnels through the
    /// Internxt VPN (runs until Ctrl-C).
    ///
    /// This is a *proxy*, not a full VPN tunnel — only traffic explicitly
    /// pointed at the local listener is routed through it (e.g. via
    /// `HTTPS_PROXY`/`ALL_PROXY`, a browser's proxy setting, or an app's
    /// `--proxy` flag). It does not change your system's default routing,
    /// and it never touches UDP.
    Proxy(VpnProxyArgs),
}

#[derive(clap::Args)]
struct CreateFolderArgs {
    /// The name for the new folder.
    #[arg(short, long)]
    name: Option<String>,
    /// Parent folder id. Leave empty for the root folder.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// Parent folder path (e.g. `/a/b`), alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
}

#[derive(Subcommand)]
enum CreateCmd {
    /// Create a folder in your Internxt Drive.
    Folder(CreateFolderArgs),
}

#[derive(clap::Args)]
struct MoveFileArgs {
    /// The id of the file to move.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the file to move, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Destination folder id. Leave empty for the root folder.
    #[arg(short, long)]
    destination: Option<String>,
    /// Destination folder path, alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
}

#[derive(clap::Args)]
struct MoveFolderArgs {
    /// The id of the folder to move.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the folder to move, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Destination folder id. Leave empty for the root folder.
    #[arg(short, long)]
    destination: Option<String>,
    /// Destination folder path, alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
}

#[derive(Subcommand)]
enum MoveCmd {
    /// Move a file into a destination folder.
    File(MoveFileArgs),
    /// Move a folder into a destination folder.
    Folder(MoveFolderArgs),
}

#[derive(clap::Args)]
struct RenameFileArgs {
    /// The id of the file to rename.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the file to rename, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// The new name for the file.
    #[arg(short, long)]
    name: Option<String>,
}

#[derive(clap::Args)]
struct RenameFolderArgs {
    /// The id of the folder to rename.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the folder to rename, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// The new name for the folder.
    #[arg(short, long)]
    name: Option<String>,
}

#[derive(Subcommand)]
enum RenameCmd {
    /// Rename a file.
    File(RenameFileArgs),
    /// Rename a folder.
    Folder(RenameFolderArgs),
}

#[derive(clap::Args)]
struct TrashFileArgs {
    /// The file to trash: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The id of the file to trash.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the file to trash, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
}

#[derive(clap::Args)]
struct TrashFolderArgs {
    /// The folder to trash: a Drive path (e.g. `/a/b`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FOLDER", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The id of the folder to trash.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the folder to trash, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
}

#[derive(clap::Args)]
struct TrashListArgs {
    /// Display additional information (modified date, size).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[derive(clap::Args)]
struct TrashRestoreFileArgs {
    /// The id of the file to restore.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// Destination folder id. Leave empty for the root folder.
    #[arg(short, long)]
    destination: Option<String>,
    /// Destination folder path, alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
}

#[derive(clap::Args)]
struct TrashRestoreFolderArgs {
    /// The id of the folder to restore.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// Destination folder id. Leave empty for the root folder.
    #[arg(short, long)]
    destination: Option<String>,
    /// Destination folder path, alternative to --destination.
    #[arg(long)]
    dest_path: Option<String>,
}

#[derive(clap::Args)]
struct TrashClearArgs {
    /// Empty the trash without confirmation.
    #[arg(short, long, default_value_t = false)]
    force: bool,
}

#[derive(Subcommand)]
enum TrashRestoreCmd {
    /// Restore a trashed file into a destination folder.
    File(TrashRestoreFileArgs),
    /// Restore a trashed folder into a destination folder.
    Folder(TrashRestoreFolderArgs),
}

#[derive(Subcommand)]
enum TrashCmd {
    /// Move a file to the trash.
    File(TrashFileArgs),
    /// Move a folder to the trash.
    Folder(TrashFolderArgs),
    /// List the contents of the trash.
    List(TrashListArgs),
    /// Restore a trashed file or folder into a destination folder.
    #[command(subcommand)]
    Restore(TrashRestoreCmd),
    /// Empty the trash permanently. This action cannot be undone.
    Clear(TrashClearArgs),
}

#[derive(clap::Args)]
struct DeletePermanentlyFileArgs {
    /// The file to permanently delete: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
    /// Positional alternative to --id.
    #[arg(value_name = "FILE", conflicts_with_all = ["id"])]
    target: Option<String>,
    /// The id of the file to permanently delete.
    #[arg(short = 'i', long)]
    id: Option<String>,
}

#[derive(clap::Args)]
struct DeletePermanentlyFolderArgs {
    /// The folder to permanently delete: a Drive path (e.g. `/a/b`) or a uuid.
    /// Positional alternative to --id.
    #[arg(value_name = "FOLDER", conflicts_with_all = ["id"])]
    target: Option<String>,
    /// The id of the folder to permanently delete.
    #[arg(short = 'i', long)]
    id: Option<String>,
}

#[derive(Subcommand)]
enum DeletePermanentlyCmd {
    /// Permanently delete a file. This action cannot be undone.
    File(DeletePermanentlyFileArgs),
    /// Permanently delete a folder. This action cannot be undone.
    Folder(DeletePermanentlyFolderArgs),
}

#[derive(clap::Args)]
struct DeleteFileArgs {
    /// The file to delete: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The id of the file to delete.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the file to delete, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Delete permanently instead of moving to the trash. This action cannot be undone.
    #[arg(long, default_value_t = false)]
    permanent: bool,
}

#[derive(clap::Args)]
struct DeleteFolderArgs {
    /// The folder to delete: a Drive path (e.g. `/a/b`) or a uuid.
    /// Positional alternative to --id/--path.
    #[arg(value_name = "FOLDER", conflicts_with_all = ["id", "path"])]
    target: Option<String>,
    /// The id of the folder to delete.
    #[arg(short = 'i', long)]
    id: Option<String>,
    /// The Drive path of the folder to delete, alternative to --id.
    #[arg(short, long)]
    path: Option<String>,
    /// Delete permanently instead of moving to the trash. This action cannot be undone.
    #[arg(long, default_value_t = false)]
    permanent: bool,
}

#[derive(Subcommand)]
enum DeleteCmd {
    /// Move a file to the trash (or permanently delete with --permanent).
    File(DeleteFileArgs),
    /// Move a folder to the trash (or permanently delete with --permanent).
    Folder(DeleteFolderArgs),
    /// Permanently delete a file or folder (cannot be undone).
    #[command(subcommand)]
    Permanently(DeletePermanentlyCmd),
}

#[derive(clap::Args)]
struct WorkspacesListArgs {
    /// Display additional information (owner, address, created at).
    #[arg(short, long, default_value_t = false)]
    extended: bool,
}

#[derive(clap::Args)]
struct WorkspacesUseArgs {
    /// The workspace to activate: its id, its name, or the number of its row in
    /// `workspaces list`.
    #[arg(short = 'i', long, conflicts_with = "personal")]
    id: Option<String>,
    /// Switch back to your personal drive space (unset the active workspace).
    #[arg(short, long, default_value_t = false)]
    personal: bool,
}

/// The workspace an admin view reads, shared by `info`/`members`/`teams`/`usage`.
#[derive(clap::Args)]
struct WorkspaceTargetArgs {
    /// The workspace to inspect: its id, its name, or the number of its row in
    /// `workspaces list`. Defaults to the active workspace.
    #[arg(value_name = "WORKSPACE")]
    workspace: Option<String>,
}

#[derive(clap::Args)]
struct WorkspacesInvitationsArgs {
    /// Maximum number of invitations to return. The server rejects anything
    /// above 25.
    #[arg(short, long, default_value_t = 25, value_parser = clap::value_parser!(u32).range(1..=25))]
    limit: u32,
    /// Number of invitations to skip (for paging).
    #[arg(short, long, default_value_t = 0)]
    offset: u32,
}

#[derive(Subcommand)]
enum AccountsCmd {
    /// List every Internxt account currently logged in on this machine.
    List,
    /// Switch the active account for subsequent commands.
    Switch {
        /// Email of the account to switch to. Omit to pick interactively.
        #[arg(short, long)]
        email: Option<String>,
    },
}

#[derive(Subcommand)]
enum WorkspacesCmd {
    /// List the workspaces you belong to.
    List(WorkspacesListArgs),
    /// Set the active workspace for subsequent commands.
    Use(WorkspacesUseArgs),
    /// Unset the active workspace (operate within your personal drive space).
    Unset,
    /// Show a workspace's details, and any workspace still awaiting setup.
    /// New — no official equivalent.
    Info(WorkspaceTargetArgs),
    /// List a workspace's members. New — no official equivalent.
    Members(WorkspaceTargetArgs),
    /// List a workspace's teams. New — no official equivalent.
    Teams(WorkspaceTargetArgs),
    /// Show a workspace's space usage, and your own share of it.
    /// New — no official equivalent.
    Usage(WorkspaceTargetArgs),
    /// List workspace invitations awaiting your response.
    /// New — no official equivalent.
    Invitations(WorkspacesInvitationsArgs),
}

#[derive(Subcommand)]
enum SyncCmd {
    /// One-way sync: make a remote Drive folder match a local folder (push).
    Up {
        /// The local directory to sync from.
        #[arg(short, long)]
        local: String,
        /// The remote folder uuid to sync into. Leave empty for the root folder.
        #[arg(short, long)]
        remote: Option<String>,
        /// The remote folder path to sync into (e.g. `/a/b`), alternative to --remote.
        #[arg(long)]
        remote_path: Option<String>,
        /// Delete remote files not present locally. Optional value: `trash`
        /// (default) or `permanent`.
        #[arg(long, num_args = 0..=1, default_missing_value = "default")]
        delete: Option<String>,
        /// Print the planned actions without transferring anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Skip empty (0-byte) files instead of uploading them. Internxt
        /// rejects empty files on free/legacy plans (HTTP 402); use this to
        /// avoid those failures instead of seeing them reported.
        #[arg(long, default_value_t = false)]
        exclude_empty_files: bool,
        #[command(flatten)]
        limit: upload_limit::UploadLimitArgs,
    },
    /// One-way sync: make a local folder match a remote Drive folder (pull).
    Down {
        /// The local directory to sync into.
        #[arg(short, long)]
        local: String,
        /// The remote folder uuid to sync from. Leave empty for the root folder.
        #[arg(short, long)]
        remote: Option<String>,
        /// The remote folder path to sync from (e.g. `/a/b`), alternative to --remote.
        #[arg(long)]
        remote_path: Option<String>,
        /// Delete local files not present remotely. Optional value: `remove`
        /// (default; OS trash not yet supported).
        #[arg(long, num_args = 0..=1, default_missing_value = "default")]
        delete: Option<String>,
        /// Print the planned actions without transferring anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum ThumbnailCmd {
    /// Generate a thumbnail for a Drive file from its own image content.
    Generate {
        /// The file: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        /// Positional alternative to --id/--path.
        #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
        target: Option<String>,
        /// The uuid of the file.
        #[arg(short, long)]
        id: Option<String>,
        /// The Drive path of the file, alternative to --id.
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Upload a custom thumbnail image for a Drive file.
    Upload {
        /// The file: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        /// Positional alternative to --id/--path.
        #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
        target: Option<String>,
        /// The uuid of the file.
        #[arg(short, long)]
        id: Option<String>,
        /// The Drive path of the file, alternative to --id.
        #[arg(short, long)]
        path: Option<String>,
        /// Local image to use as the thumbnail.
        #[arg(short, long)]
        file: String,
        /// Upload the image as-is instead of resizing it to a 300x300 PNG.
        #[arg(long, default_value_t = false)]
        raw: bool,
    },
    /// Download a Drive file's current thumbnail.
    Download {
        /// The file: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        /// Positional alternative to --id/--path.
        #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
        target: Option<String>,
        /// The uuid of the file.
        #[arg(short, long)]
        id: Option<String>,
        /// The Drive path of the file, alternative to --id.
        #[arg(short, long)]
        path: Option<String>,
        /// Directory to write the thumbnail into (default: current dir).
        #[arg(short, long)]
        directory: Option<String>,
        /// Overwrite an existing local file.
        #[arg(short, long, default_value_t = false)]
        overwrite: bool,
        /// Which thumbnail to fetch when a file has several (0-based, default 0).
        #[arg(long)]
        index: Option<usize>,
    },
    /// Display a Drive file's thumbnail inline in the terminal (Kitty/iTerm2, with
    /// a Unicode half-block fallback).
    #[cfg(feature = "termimage")]
    #[command(alias = "show")]
    Display {
        /// The file: a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        /// Positional alternative to --id/--path.
        #[arg(value_name = "FILE", conflicts_with_all = ["id", "path"])]
        target: Option<String>,
        /// The uuid of the file.
        #[arg(short, long)]
        id: Option<String>,
        /// The Drive path of the file, alternative to --id.
        #[arg(short, long)]
        path: Option<String>,
        /// Which thumbnail to show when a file has several (0-based, default 0).
        #[arg(long)]
        index: Option<usize>,
        /// Max render width in terminal cells.
        #[arg(short, long)]
        width: Option<u32>,
        /// Max render height in terminal cells.
        #[arg(short = 'H', long)]
        height: Option<u32>,
    },
}

#[derive(Subcommand)]
enum VersionsCmd {
    /// List the stored versions of a file, newest first.
    List {
        /// The file, as a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        #[arg(value_name = "FILE")]
        file: String,
    },
    /// Make a stored version the file's current content.
    ///
    /// The file keeps its uuid. Versions newer than the restored one are
    /// dropped, and this cannot be undone.
    Restore {
        /// The file, as a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        #[arg(value_name = "FILE")]
        file: String,
        /// The version id, from `versions list`.
        #[arg(value_name = "VERSION_ID")]
        version_id: String,
    },
    /// Permanently delete one stored version. The file's current content is
    /// untouched. This action cannot be undone.
    Delete {
        /// The file, as a Drive path (e.g. `/a/b/report.pdf`) or a uuid.
        #[arg(value_name = "FILE")]
        file: String,
        /// The version id, from `versions list`.
        #[arg(value_name = "VERSION_ID")]
        version_id: String,
    },
}

/// Fold a positional `[TARGET]` — a Drive path or a uuid — into the
/// `(--id, --path)` pair every resolver takes.
///
/// Which one it is comes from [`paths::split_id_or_path`], the same rule the
/// commands that only take a positional (`tree`, `du`, `versions`, `shared`)
/// use: a uuid-shaped value is an id, anything else a path, and a leading `/`
/// forces a path for a folder literally named like a uuid. Clap rejects giving
/// the positional and the flags together, so this is a straight either/or.
fn target_or_flags<'a>(
    target: Option<&'a str>,
    id: Option<&'a str>,
    path: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    match target {
        Some(t) => paths::split_id_or_path(Some(t)),
        None => (id, path),
    }
}

/// Resolve a required flag: use the given value, else prompt interactively
/// (upstream's `CLIUtils.getValueFromFlag` fallback), else error in non-interactive mode.
fn required_or_prompt(value: Option<String>, flag: &str, prompt_msg: &str) -> Result<String> {
    match value {
        Some(v) => Ok(v),
        None if output::is_non_interactive() => {
            Err(anyhow::anyhow!("No value provided for required flag: {flag}"))
        }
        None => output::prompt_line(prompt_msg, flag),
    }
}

/// Prints every command in the tree, including ones hidden from normal
/// `--help` output (the flat/hyphenated compatibility aliases).
fn print_help_all() {
    let cmd = Cli::command();
    println!("All commands, including hidden compatibility aliases ([hidden]):\n");
    print_subcommands(&cmd, 0);
}

fn print_subcommands(cmd: &clap::Command, depth: usize) {
    let indent = "  ".repeat(depth);
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let hidden = if sub.is_hide_set() { " [hidden]" } else { "" };
        let aliases: Vec<&str> = sub.get_all_aliases().collect();
        let alias_str = if aliases.is_empty() {
            String::new()
        } else {
            format!(" (alias: {})", aliases.join(", "))
        };
        let about = sub.get_about().map(|s| s.to_string()).unwrap_or_default();
        println!("{indent}{}{}{} - {}", sub.get_name(), alias_str, hidden, about);
        print_subcommands(sub, depth + 1);
    }
}

async fn run_legacy_login(
    email: Option<String>,
    password: Option<String>,
    twofactor: Option<String>,
    twofactortoken: Option<String>,
    add: bool,
    replace: bool,
) -> Result<()> {
    let email = match email {
        Some(e) => e,
        None if output::is_non_interactive() => {
            return Err(anyhow::anyhow!("No value provided for required flag: email"))
        }
        None => output::prompt_line("What is your email? ", "email")?,
    };
    let password = match password {
        Some(p) => p,
        None if output::is_non_interactive() => {
            return Err(anyhow::anyhow!(
                "No value provided for required flag: password"
            ))
        }
        None => output::prompt_password("What is your password? ", "password")?,
    };
    let creds = auth::login(
        &email,
        &password,
        twofactor.as_deref(),
        twofactortoken.as_deref(),
    )
    .await?;
    auth::save_login_credentials(&creds, add, replace)?;
    let message = format!("Successfully logged in to: {}", creds.user.email);
    output::emit(
        &format!("✓ {message}"),
        serde_json::json!({ "success": true, "message": message, "login": creds }),
    );
    Ok(())
}

#[cfg(feature = "sso")]
async fn run_sso_login(host: Option<String>, port: Option<u16>, add: bool, replace: bool) -> Result<()> {
    let creds = sso::login(host.as_deref(), port).await?;
    auth::save_login_credentials(&creds, add, replace)?;
    let message = format!("Successfully logged in to: {}", creds.user.email);
    output::emit(
        &format!("✓ {message}"),
        serde_json::json!({ "success": true, "message": message, "login": creds }),
    );
    Ok(())
}

// ---- shared command bodies, called from both the flat and space-form dispatch ----

async fn do_upload_file(args: UploadFileArgs) -> Result<()> {
    commands::upload_file(
        args.file.as_deref(),
        args.destination.as_deref(),
        args.dest_path.as_deref(),
        args.stdin,
        args.name.as_deref(),
        args.size,
        args.overwrite,
        &args.limit,
    )
    .await
}

async fn do_upload_folder(args: UploadFolderArgs) -> Result<()> {
    let folder = required_or_prompt(
        args.folder,
        "folder",
        "What is the path to the folder on your computer? ",
    )?;
    commands::upload_folder(
        &folder,
        args.destination.as_deref(),
        args.dest_path.as_deref(),
        args.exclude_empty_files,
        args.overwrite,
        &args.limit,
    )
    .await
}

async fn do_download_file(args: DownloadFileArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    commands::download_file(
        id,
        path,
        args.directory.as_deref(),
        args.overwrite,
        args.stdout,
        args.legacy_write,
    )
    .await
}

async fn do_download_folder(args: DownloadFolderArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    sync::download_folder(
        id,
        path,
        args.directory.as_deref(),
        args.overwrite,
    )
    .await
}

/// Resolve `mount`/`serve`'s `--folder-uuid`/`--path` pair into the single
/// `ServeConfig::folder_uuid` slot every backend already reads. `--path`
/// covers real Drive paths (unchanged: `--folder-uuid` is still the faster,
/// no-lookup option) and the `//`/`//backups` virtual groupings, encoded as
/// a sentinel string via `paths::encode_virtual_root`/`VIRTUAL_BACKUPS_UUID`
/// so nothing downstream (any backend's inode/handle table, the shared
/// `fetch_folder_updated_at`) needs to change — they just carry an opaque
/// `String` they already carried.
#[cfg(any(feature = "webdav", feature = "fuse", feature = "smb", feature = "nfs", feature = "sftp"))]
async fn resolve_serve_root(folder_uuid: Option<String>, path: Option<String>) -> Result<Option<String>> {
    if folder_uuid.is_some() && path.is_some() {
        return Err(anyhow::anyhow!("Provide either --folder-uuid or --path, not both"));
    }
    let Some(path) = path.filter(|p| !p.trim().is_empty()) else {
        return Ok(folder_uuid);
    };
    let creds = auth::get_auth_details().await?;
    let api = internxt_core::api::DriveApi::for_credentials(&creds);
    match paths::resolve_path_or_virtual(&api, &creds.token, creds.root_folder(), &path, paths::Expect::Folder).await? {
        paths::PathTarget::Real(r) => Ok(Some(r.uuid)),
        paths::PathTarget::Virtual(paths::VirtualNode::Root) => {
            Ok(Some(paths::encode_virtual_root(creds.root_folder())))
        }
        paths::PathTarget::Virtual(paths::VirtualNode::BackupsRoot) => {
            Ok(Some(paths::VIRTUAL_BACKUPS_UUID.to_string()))
        }
    }
}

async fn do_backups_devices_create(args: BackupsDevicesCreateArgs) -> Result<()> {
    let name = required_or_prompt(args.name, "name", "What is the name of the new device? ")?;
    backups::devices_create(&name).await
}

async fn do_backups_devices_rename(args: BackupsDevicesRenameArgs) -> Result<()> {
    let name = required_or_prompt(args.name, "name", "What is the new name of the device? ")?;
    backups::devices_rename(&args.device, &name).await
}

async fn do_compare_file(args: CompareFileArgs) -> Result<()> {
    compare::compare_file(
        &args.local,
        args.id.as_deref(),
        args.path.as_deref(),
        args.metadata_only,
        args.check_modified,
    )
    .await
}

async fn do_compare_folder(args: CompareFolderArgs) -> Result<()> {
    compare::compare_folder(
        &args.local,
        args.id.as_deref(),
        args.path.as_deref(),
        args.metadata_only,
        args.check_modified,
        args.list,
    )
    .await
}

async fn do_create_folder(args: CreateFolderArgs) -> Result<()> {
    let name = required_or_prompt(
        args.name,
        "name",
        "What would you like to name the new folder? ",
    )?;
    drive_ops::create_folder(&name, args.id.as_deref(), args.path.as_deref()).await
}

async fn do_move_file(args: MoveFileArgs) -> Result<()> {
    drive_ops::move_file(
        args.id.as_deref(),
        args.path.as_deref(),
        args.destination.as_deref(),
        args.dest_path.as_deref(),
    )
    .await
}

async fn do_move_folder(args: MoveFolderArgs) -> Result<()> {
    drive_ops::move_folder(
        args.id.as_deref(),
        args.path.as_deref(),
        args.destination.as_deref(),
        args.dest_path.as_deref(),
    )
    .await
}

async fn do_rename_file(args: RenameFileArgs) -> Result<()> {
    let name = required_or_prompt(args.name, "name", "What is the new name of the file? ")?;
    drive_ops::rename_file(args.id.as_deref(), args.path.as_deref(), &name).await
}

async fn do_rename_folder(args: RenameFolderArgs) -> Result<()> {
    let name = required_or_prompt(args.name, "name", "What is the new name of the folder? ")?;
    drive_ops::rename_folder(args.id.as_deref(), args.path.as_deref(), &name).await
}

async fn do_delete_file(args: DeleteFileArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    drive_ops::delete_file(id, path, args.permanent).await
}

async fn do_delete_folder(args: DeleteFolderArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    drive_ops::delete_folder(id, path, args.permanent).await
}

async fn do_trash_file(args: TrashFileArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    drive_ops::trash_file(id, path).await
}

async fn do_trash_folder(args: TrashFolderArgs) -> Result<()> {
    let (id, path) = target_or_flags(args.target.as_deref(), args.id.as_deref(), args.path.as_deref());
    drive_ops::trash_folder(id, path).await
}

async fn do_trash_list(args: TrashListArgs) -> Result<()> {
    drive_ops::trash_list(args.extended).await
}

async fn do_trash_restore_file(args: TrashRestoreFileArgs) -> Result<()> {
    let id = required_or_prompt(args.id, "id", "What is the file id you want to restore? ")?;
    drive_ops::trash_restore_file(&id, args.destination.as_deref(), args.dest_path.as_deref()).await
}

async fn do_trash_restore_folder(args: TrashRestoreFolderArgs) -> Result<()> {
    let id = required_or_prompt(args.id, "id", "What is the folder id you want to restore? ")?;
    drive_ops::trash_restore_folder(&id, args.destination.as_deref(), args.dest_path.as_deref()).await
}

async fn do_trash_clear(args: TrashClearArgs) -> Result<()> {
    drive_ops::trash_clear(args.force).await
}

async fn do_delete_permanently_file(args: DeletePermanentlyFileArgs) -> Result<()> {
    // A positional path is resolved by the same call `delete file --permanent
    // --path` makes; only the uuid form goes straight through.
    let (target_id, target_path) = target_or_flags(args.target.as_deref(), None, None);
    if let Some(path) = target_path {
        return drive_ops::delete_file(None, Some(path), true).await;
    }
    let args = DeletePermanentlyFileArgs {
        id: args.id.or(target_id.map(str::to_string)),
        target: None,
    };
    let id = required_or_prompt(
        args.id,
        "id",
        "What is the file id you want to permanently delete? (This action cannot be undone) ",
    )?;
    drive_ops::delete_permanently_file(&id).await
}

async fn do_delete_permanently_folder(args: DeletePermanentlyFolderArgs) -> Result<()> {
    let (target_id, target_path) = target_or_flags(args.target.as_deref(), None, None);
    if let Some(path) = target_path {
        return drive_ops::delete_folder(None, Some(path), true).await;
    }
    let args = DeletePermanentlyFolderArgs {
        id: args.id.or(target_id.map(str::to_string)),
        target: None,
    };
    let id = required_or_prompt(
        args.id,
        "id",
        "What is the folder id you want to permanently delete? (This action cannot be undone) ",
    )?;
    drive_ops::delete_permanently_folder(&id).await
}

async fn do_workspaces_list(args: WorkspacesListArgs) -> Result<()> {
    workspaces::list(args.extended).await
}

async fn do_workspaces_use(args: WorkspacesUseArgs) -> Result<()> {
    workspaces::use_workspace(args.id.as_deref(), args.personal).await
}

#[tokio::main]
async fn main() {
    // Load .env (if present) before parsing args/env, so IXR_* vars can live
    // there instead of the real environment. Never overrides vars already set
    // in the environment.
    #[cfg(feature = "dotenv")]
    let _ = dotenvy::dotenv();

    // Identify as this front-end, not the official node CLI. Env
    // (IXR_INTERNXT_CLIENT / IXR_INTERNXT_VERSION) overrides for ad-hoc use —
    // env policy is the front-end's concern, so core stays env-free.
    internxt_core::config::set_client_identity(
        std::env::var("IXR_INTERNXT_CLIENT").unwrap_or_else(|_| "internxt-cli-rust".to_string()),
        std::env::var("IXR_INTERNXT_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
    );
    // User-Agent on every request. Core defaults it to `<client>/<version>`
    // (Internxt's Cloudflare WAF 403s requests that send none);
    // IXR_USER_AGENT overrides it for ad-hoc use.
    if let Ok(ua) = std::env::var("IXR_USER_AGENT")
        && !ua.trim().is_empty()
        && !internxt_core::config::set_user_agent(ua)
    {
        eprintln!("Warning: ignoring IXR_USER_AGENT: not a valid HTTP header value");
    }
    let cli = Cli::parse();
    output::set_json(cli.json);
    output::set_non_interactive(cli.non_interactive);
    output::set_no_timeout(cli.no_timeout);
    if let Err(e) = run(cli).await {
        let (message, code) = output::describe_fatal(&e);
        if output::is_json() {
            output::emit_error_with_code(&message, code);
        } else {
            eprintln!("✕ Error: {message}");
        }
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Login {
            host,
            port,
            email,
            password,
            twofactor,
            twofactortoken,
            add,
            replace,
        } => {
            // Any legacy-only flag picks the password flow; otherwise SSO. The
            // SSO-only --host/--port (also settable via env) don't apply then.
            #[cfg(feature = "sso")]
            if email.is_some() || password.is_some() || twofactor.is_some() || twofactortoken.is_some() {
                let _ = (host, port);
                run_legacy_login(email, password, twofactor, twofactortoken, add, replace).await?;
            } else {
                run_sso_login(host, port, add, replace).await?;
            }
            #[cfg(not(feature = "sso"))]
            {
                let _ = (host, port);
                run_legacy_login(email, password, twofactor, twofactortoken, add, replace).await?;
            }
        }
        Commands::LoginLegacy {
            email,
            password,
            twofactor,
            twofactortoken,
            add,
            replace,
        } => {
            run_legacy_login(email, password, twofactor, twofactortoken, add, replace).await?;
        }
        Commands::LoginSso { host, port, add, replace } => {
            #[cfg(feature = "sso")]
            run_sso_login(host, port, add, replace).await?;
            #[cfg(not(feature = "sso"))]
            {
                let _ = (host, port, add, replace);
                return Err(anyhow::anyhow!(
                    "SSO login is not available: this binary was built without the `sso` feature"
                ));
            }
        }
        Commands::UploadFile(args) => do_upload_file(args).await?,
        Commands::UploadFolder(args) => do_upload_folder(args).await?,
        Commands::DownloadFile(args) => do_download_file(args).await?,
        Commands::DownloadFolder(args) => do_download_folder(args).await?,
        Commands::Logout { all } => drive_ops::logout(all).await?,
        Commands::Whoami { show_secrets } => drive_ops::whoami(show_secrets).await?,
        Commands::Accounts(cmd) => match cmd {
            AccountsCmd::List => accounts::list().await?,
            AccountsCmd::Switch { email } => accounts::switch(email).await?,
        },
        Commands::Usage => drive_ops::usage().await?,
        Commands::List { target, id, path, extended } => {
            let (id, path) = target_or_flags(target.as_deref(), id.as_deref(), path.as_deref());
            drive_ops::list(id, path, extended).await?
        }
        Commands::Recents { limit, extended } => recents::recents(limit, extended).await?,
        Commands::Du { folder, children, bytes } => {
            du::du(folder.as_deref(), children, bytes).await?
        }
        Commands::Tree { folder, depth, folders_only, extended, stats } => {
            tree::tree(folder.as_deref(), depth, folders_only, extended, stats).await?
        }
        Commands::Search(args) => {
            search::search(
                &args.query,
                &args.types,
                args.min_size.as_deref(),
                args.max_size.as_deref(),
                args.modified_after.as_deref(),
                args.modified_before.as_deref(),
                args.offset,
                args.extended,
            )
            .await?
        }
        Commands::CreateFolder(args) => do_create_folder(args).await?,
        Commands::MoveFile(args) => do_move_file(args).await?,
        Commands::MoveFolder(args) => do_move_folder(args).await?,
        Commands::RenameFile(args) => do_rename_file(args).await?,
        Commands::RenameFolder(args) => do_rename_folder(args).await?,
        Commands::TrashFile(args) => do_trash_file(args).await?,
        Commands::TrashFolder(args) => do_trash_folder(args).await?,
        Commands::TrashList(args) => do_trash_list(args).await?,
        Commands::TrashRestoreFile(args) => do_trash_restore_file(args).await?,
        Commands::TrashRestoreFolder(args) => do_trash_restore_folder(args).await?,
        Commands::TrashClear(args) => do_trash_clear(args).await?,
        Commands::DeletePermanentlyFile(args) => do_delete_permanently_file(args).await?,
        Commands::DeletePermanentlyFolder(args) => do_delete_permanently_folder(args).await?,
        Commands::DeleteFile(args) => do_delete_file(args).await?,
        Commands::DeleteFolder(args) => do_delete_folder(args).await?,
        Commands::WorkspacesList(args) => do_workspaces_list(args).await?,
        Commands::WorkspacesUse(args) => do_workspaces_use(args).await?,
        Commands::WorkspacesUnset => workspaces::unset().await?,
        Commands::SyncUp {
            local,
            remote,
            remote_path,
            delete,
            dry_run,
            exclude_empty_files,
            limit,
        } => {
            sync::sync_up(
                &local,
                remote.as_deref(),
                remote_path.as_deref(),
                delete.as_deref(),
                dry_run,
                exclude_empty_files,
                &limit,
            )
            .await?
        }
        Commands::SyncDown {
            local,
            remote,
            remote_path,
            delete,
            dry_run,
        } => {
            sync::sync_down(
                &local,
                remote.as_deref(),
                remote_path.as_deref(),
                delete.as_deref(),
                dry_run,
            )
            .await?
        }
        Commands::IdFromPath { target, path } => {
            let path = required_or_prompt(
                target.or(path),
                "path",
                "What is the Drive path? ",
            )?;
            // A uuid here is the other command's input, and resolving it as a
            // path would fail with a confusing "no such item" instead.
            if paths::looks_like_uuid(path.trim()) {
                return Err(anyhow::anyhow!(
                    "'{path}' is a uuid, not a path — use `ixr path-from-id {path}` \
                     (or write a leading `/` if a folder is really named that)"
                ));
            }
            paths::cmd_id_from_path(&path).await?
        }
        Commands::PathFromId { target, id } => {
            let id = required_or_prompt(target.or(id), "id", "What is the uuid? ")?;
            if !paths::looks_like_uuid(id.trim()) {
                return Err(anyhow::anyhow!(
                    "'{id}' is not a uuid — use `ixr id-from-path {id}` to go the other way"
                ));
            }
            paths::cmd_path_from_id(&id).await?
        }
        Commands::Thumbnail(cmd) => match cmd {
            ThumbnailCmd::Generate { target, id, path } => {
                let (id, path) = target_or_flags(target.as_deref(), id.as_deref(), path.as_deref());
                thumbnail_ops::generate(id, path).await?
            }
            ThumbnailCmd::Upload {
                target,
                id,
                path,
                file,
                raw,
            } => {
                let (id, path) = target_or_flags(target.as_deref(), id.as_deref(), path.as_deref());
                thumbnail_ops::upload(id, path, &file, raw).await?
            }
            ThumbnailCmd::Download {
                target,
                id,
                path,
                directory,
                overwrite,
                index,
            } => {
                let (id, path) = target_or_flags(target.as_deref(), id.as_deref(), path.as_deref());
                thumbnail_ops::download(id, path, directory.as_deref(), overwrite, index).await?
            }
            #[cfg(feature = "termimage")]
            ThumbnailCmd::Display {
                target,
                id,
                path,
                index,
                width,
                height,
            } => {
                let (id, path) = target_or_flags(target.as_deref(), id.as_deref(), path.as_deref());
                thumbnail_ops::display(id, path, index, width, height).await?
            }
        },
        Commands::Versions(cmd) => match cmd {
            VersionsCmd::List { file } => versions::list(&file).await?,
            VersionsCmd::Restore { file, version_id } => {
                versions::restore(&file, &version_id).await?
            }
            VersionsCmd::Delete { file, version_id } => {
                versions::delete(&file, &version_id).await?
            }
        },
        #[cfg(any(feature = "webdav", feature = "fuse", feature = "smb"))]
        Commands::Serve {
            protocols,
            folder_uuid,
            path,
            cache_ttl,
            no_cache,
            recent_window,
            delete_permanently,
            spool,
            spool_dir,
            max_concurrent_uploads,
            read_only,
            verbose,
            limit,
            #[cfg(feature = "webdav")]
            webdav_host,
            #[cfg(feature = "webdav")]
            webdav_port,
            #[cfg(feature = "webdav")]
            webdav_https,
            #[cfg(feature = "webdav")]
            webdav_cert,
            #[cfg(feature = "webdav")]
            webdav_key,
            #[cfg(feature = "webdav")]
            webdav_timeout,
            #[cfg(feature = "webdav")]
            webdav_create_full_path,
            #[cfg(feature = "webdav")]
            webdav_custom_auth,
            #[cfg(feature = "webdav")]
            webdav_username,
            #[cfg(feature = "webdav")]
            webdav_password,
            #[cfg(feature = "fuse")]
            fuse_mountpoint,
            #[cfg(all(unix, feature = "fuse"))]
            fuse_allow_other,
            #[cfg(feature = "smb")]
            smb_host,
            #[cfg(feature = "smb")]
            smb_port,
            #[cfg(feature = "smb")]
            smb_share,
            #[cfg(feature = "smb")]
            smb_username,
            #[cfg(feature = "smb")]
            smb_password,
            #[cfg(feature = "nfs")]
            nfs_host,
            #[cfg(feature = "nfs")]
            nfs_port,
            #[cfg(feature = "sftp")]
            sftp_host,
            #[cfg(feature = "sftp")]
            sftp_port,
            #[cfg(feature = "sftp")]
            sftp_username,
            #[cfg(feature = "sftp")]
            sftp_password,
            #[cfg(feature = "sftp")]
            sftp_host_key,
        } => {
            let protocols = serve::run::parse_protocols(&protocols)?;
            serve::log::set_verbose(verbose);
            let cache_ttl = if no_cache { 0 } else { cache_ttl };
            let spool_dir = spool_dir.map(std::path::PathBuf::from);
            // `spool` only affects the WebDAV backend (FUSE writes always spool);
            // acknowledge it on builds without WebDAV so it isn't flagged unused.
            #[cfg(not(feature = "webdav"))]
            let _ = spool;

            #[cfg(feature = "webdav")]
            let webdav = if protocols.contains(&serve::run::Protocol::Webdav) {
                let custom = if webdav_custom_auth {
                    match (webdav_username, webdav_password) {
                        (Some(u), Some(p)) => Some((u, p)),
                        _ => {
                            return Err(anyhow::anyhow!(
                                "--webdav-custom-auth requires --webdav-username and --webdav-password"
                            ))
                        }
                    }
                } else {
                    None
                };
                Some(webdav::WebdavConfig {
                    host: webdav_host,
                    port: webdav_port,
                    protocol: if webdav_https {
                        webdav::Protocol::Https
                    } else {
                        webdav::Protocol::Http
                    },
                    timeout_minutes: webdav_timeout,
                    create_full_path: webdav_create_full_path,
                    custom_auth: custom,
                    delete_permanently,
                    read_only,
                    spool,
                    spool_dir: spool_dir.clone(),
                    cert: webdav_cert.map(std::path::PathBuf::from),
                    key: webdav_key.map(std::path::PathBuf::from),
                })
            } else {
                None
            };

            #[cfg(feature = "fuse")]
            let fuse = if protocols.contains(&serve::run::Protocol::Fuse) {
                let mountpoint = fuse_mountpoint.ok_or_else(|| {
                    anyhow::anyhow!("serving `fuse` requires --fuse-mountpoint <MOUNTPOINT>")
                })?;
                #[cfg(unix)]
                let allow_other = fuse_allow_other;
                #[cfg(not(unix))]
                let allow_other = false;
                Some(fuse::MountConfig {
                    mountpoint: std::path::PathBuf::from(mountpoint),
                    cache_ttl,
                    delete_permanently,
                    spool_dir: spool_dir.clone(),
                    read_only,
                    allow_other,
                    recent_window,
                })
            } else {
                None
            };

            #[cfg(feature = "smb")]
            let smb = if protocols.contains(&serve::run::Protocol::Smb) {
                Some(smb::SmbConfig {
                    host: smb_host,
                    port: smb_port,
                    share_name: smb_share,
                    username: smb_username,
                    password: smb_password,
                    delete_permanently,
                    read_only,
                    spool_dir: spool_dir.clone(),
                    max_transfer_size: 1024 * 1024,
                    recent_window,
                })
            } else {
                None
            };

            #[cfg(feature = "nfs")]
            let nfs = if protocols.contains(&serve::run::Protocol::Nfs) {
                Some(nfs::NfsConfig {
                    host: nfs_host,
                    port: nfs_port,
                    delete_permanently,
                    read_only,
                    spool_dir: spool_dir.clone(),
                    recent_window,
                })
            } else {
                None
            };

            #[cfg(feature = "sftp")]
            let sftp = if protocols.contains(&serve::run::Protocol::Sftp) {
                Some(sftp::SftpConfig {
                    host: sftp_host,
                    port: sftp_port,
                    username: sftp_username,
                    password: sftp_password,
                    host_key: sftp_host_key.map(std::path::PathBuf::from),
                    delete_permanently,
                    read_only,
                    spool_dir: spool_dir.clone(),
                    recent_window,
                })
            } else {
                None
            };

            let config = serve::run::ServeConfig {
                protocols,
                folder_uuid: resolve_serve_root(folder_uuid, path).await?,
                cache_ttl,
                max_concurrent_uploads,
                upload_limit: limit,
                #[cfg(feature = "webdav")]
                webdav,
                #[cfg(feature = "fuse")]
                fuse,
                #[cfg(feature = "smb")]
                smb,
                #[cfg(feature = "nfs")]
                nfs,
                #[cfg(feature = "sftp")]
                sftp,
            };
            serve::run::run(config).await?;
        }
        #[cfg(feature = "fuse")]
        Commands::Mount {
            mountpoint,
            folder_uuid,
            path,
            cache_ttl,
            no_cache,
            recent_window,
            delete_permanently,
            spool_dir,
            max_concurrent_uploads,
            read_only,
            #[cfg(unix)]
            allow_other,
            verbose,
            limit,
        } => {
            serve::log::set_verbose(verbose);
            let cache_ttl = if no_cache { 0 } else { cache_ttl };
            #[cfg(not(unix))]
            let allow_other = false;
            let mount = fuse::MountConfig {
                mountpoint: std::path::PathBuf::from(mountpoint),
                cache_ttl,
                delete_permanently,
                spool_dir: spool_dir.map(std::path::PathBuf::from),
                read_only,
                allow_other,
                recent_window,
            };
            let config = serve::run::ServeConfig {
                protocols: vec![serve::run::Protocol::Fuse],
                folder_uuid: resolve_serve_root(folder_uuid, path).await?,
                cache_ttl,
                max_concurrent_uploads,
                upload_limit: limit,
                #[cfg(feature = "webdav")]
                webdav: None,
                fuse: Some(mount),
                #[cfg(feature = "smb")]
                smb: None,
                #[cfg(feature = "nfs")]
                nfs: None,
                #[cfg(feature = "sftp")]
                sftp: None,
            };
            serve::run::run(config).await?;
        }

        // ---- space-form dispatch: delegates to the exact same bodies as the
        // flat commands above ----
        Commands::Upload(cmd) => match cmd {
            UploadCmd::File(args) => do_upload_file(args).await?,
            UploadCmd::Folder(args) => do_upload_folder(args).await?,
        },
        Commands::Download(cmd) => match cmd {
            DownloadCmd::File(args) => do_download_file(args).await?,
            DownloadCmd::Folder(args) => do_download_folder(args).await?,
        },
        Commands::Create(cmd) => match cmd {
            CreateCmd::Folder(args) => do_create_folder(args).await?,
        },
        Commands::Move(cmd) => match cmd {
            MoveCmd::File(args) => do_move_file(args).await?,
            MoveCmd::Folder(args) => do_move_folder(args).await?,
        },
        Commands::Rename(cmd) => match cmd {
            RenameCmd::File(args) => do_rename_file(args).await?,
            RenameCmd::Folder(args) => do_rename_folder(args).await?,
        },
        Commands::Trash(cmd) => match cmd {
            TrashCmd::File(args) => do_trash_file(args).await?,
            TrashCmd::Folder(args) => do_trash_folder(args).await?,
            TrashCmd::List(args) => do_trash_list(args).await?,
            TrashCmd::Clear(args) => do_trash_clear(args).await?,
            TrashCmd::Restore(restore) => match restore {
                TrashRestoreCmd::File(args) => do_trash_restore_file(args).await?,
                TrashRestoreCmd::Folder(args) => do_trash_restore_folder(args).await?,
            },
        },
        Commands::Delete(cmd) => match cmd {
            DeleteCmd::File(args) => do_delete_file(args).await?,
            DeleteCmd::Folder(args) => do_delete_folder(args).await?,
            DeleteCmd::Permanently(perm) => match perm {
                DeletePermanentlyCmd::File(args) => do_delete_permanently_file(args).await?,
                DeletePermanentlyCmd::Folder(args) => do_delete_permanently_folder(args).await?,
            },
        },
        Commands::Workspaces(cmd) => match cmd {
            WorkspacesCmd::List(args) => do_workspaces_list(args).await?,
            WorkspacesCmd::Use(args) => do_workspaces_use(args).await?,
            WorkspacesCmd::Unset => workspaces::unset().await?,
            WorkspacesCmd::Info(args) => workspaces::info(args.workspace.as_deref()).await?,
            WorkspacesCmd::Members(args) => workspaces::members(args.workspace.as_deref()).await?,
            WorkspacesCmd::Teams(args) => workspaces::teams(args.workspace.as_deref()).await?,
            WorkspacesCmd::Usage(args) => workspaces::usage(args.workspace.as_deref()).await?,
            WorkspacesCmd::Invitations(args) => {
                workspaces::invitations(args.limit, args.offset).await?
            }
        },
        Commands::Sync(cmd) => match cmd {
            SyncCmd::Up {
                local,
                remote,
                remote_path,
                delete,
                dry_run,
                exclude_empty_files,
                limit,
            } => {
                sync::sync_up(
                    &local,
                    remote.as_deref(),
                    remote_path.as_deref(),
                    delete.as_deref(),
                    dry_run,
                    exclude_empty_files,
                    &limit,
                )
                .await?
            }
            SyncCmd::Down {
                local,
                remote,
                remote_path,
                delete,
                dry_run,
            } => {
                sync::sync_down(&local, remote.as_deref(), remote_path.as_deref(), delete.as_deref(), dry_run)
                    .await?
            }
        },
        Commands::Compare(cmd) => match cmd {
            CompareCmd::File(args) => do_compare_file(args).await?,
            CompareCmd::Folder(args) => do_compare_folder(args).await?,
        },
        Commands::Backups(cmd) => match cmd {
            BackupsCmd::Devices(dcmd) => match dcmd {
                BackupsDevicesCmd::List(args) => backups::devices_list(args.extended, args.all).await?,
                BackupsDevicesCmd::Create(args) => do_backups_devices_create(args).await?,
                BackupsDevicesCmd::Rename(args) => do_backups_devices_rename(args).await?,
                BackupsDevicesCmd::Delete(args) => backups::devices_delete(&args.device, args.force).await?,
            },
            BackupsCmd::List(args) => backups::list(&args.device, args.path.as_deref(), args.extended).await?,
            BackupsCmd::Download(args) => {
                backups::download(&args.device, args.path.as_deref(), args.directory.as_deref(), args.overwrite)
                    .await?
            }
            BackupsCmd::GetId(args) => backups::get_id(&args.device, args.path.as_deref()).await?,
        },
        Commands::Shared(cmd) => match cmd {
            SharedCmd::List(args) => {
                sharing::list(
                    sharing::Direction::from_flags(args.with_me, args.by_me),
                    args.page,
                    args.per_page,
                    &args.order_by,
                    args.extended,
                )
                .await?
            }
            SharedCmd::Info(args) => sharing::info(&args.item, args.item_type.as_deref()).await?,
            SharedCmd::Invites(args) => sharing::invites(args.limit, args.offset).await?,
            SharedCmd::Roles => sharing::roles().await?,
            SharedCmd::Domains => sharing::domains().await?,
            SharedCmd::Revoke(args) => sharing::revoke(&args.item, args.item_type.as_deref()).await?,
        },
        Commands::Favorites(cmd) => match cmd {
            FavoritesCmd::List(args) => {
                favorites::list(
                    args.item_type.as_deref(),
                    args.limit,
                    args.offset,
                    args.sort.as_deref(),
                    args.order.as_deref(),
                    args.extended,
                )
                .await?
            }
            FavoritesCmd::Add(args) => {
                favorites::set(&args.item, args.item_type.as_deref(), true).await?
            }
            FavoritesCmd::Remove(args) => {
                favorites::set(&args.item, args.item_type.as_deref(), false).await?
            }
        },
        #[cfg(feature = "vpn")]
        Commands::Vpn(cmd) => match cmd {
            VpnCmd::Locations => vpn::locations().await?,
            VpnCmd::Proxy(args) => {
                vpn::proxy(
                    &args.protocols,
                    &args.location,
                    &args.https_host,
                    args.https_port,
                    &args.socks5_host,
                    args.socks5_port,
                    args.verbose,
                )
                .await?
            }
        },
        Commands::HelpAll => print_help_all(),
        #[cfg(feature = "self-update")]
        Commands::Update { check, yes, pre_release, patch_only, version } => {
            self_update_cmd::run(check, yes, pre_release, patch_only, version).await?
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::target_or_flags;

    #[test]
    fn a_positional_uuid_becomes_the_id_and_anything_else_the_path() {
        let uuid = "00000000-0000-0000-0000-000000000000";
        assert_eq!(target_or_flags(Some(uuid), None, None), (Some(uuid), None));
        assert_eq!(
            target_or_flags(Some("/Docs/report.pdf"), None, None),
            (None, Some("/Docs/report.pdf"))
        );
        // A folder literally named like a uuid is still reachable: the leading
        // slash makes it a path.
        let named = "/00000000-0000-0000-0000-000000000000";
        assert_eq!(target_or_flags(Some(named), None, None), (None, Some(named)));
    }

    #[test]
    fn the_flags_are_used_when_there_is_no_positional() {
        assert_eq!(target_or_flags(None, Some("an-id"), None), (Some("an-id"), None));
        assert_eq!(target_or_flags(None, None, Some("/a/b")), (None, Some("/a/b")));
        // Neither given: the caller decides what "absent" means (root, prompt,
        // or error), exactly as before this argument existed.
        assert_eq!(target_or_flags(None, None, None), (None, None));
    }

    #[test]
    fn the_positional_wins_over_flags_that_clap_would_have_rejected() {
        // `conflicts_with_all` makes this combination a usage error, so it can
        // only be reached by constructing the args in code — pin the behaviour
        // anyway rather than leaving it to chance.
        assert_eq!(
            target_or_flags(Some("/a/b"), Some("an-id"), Some("/other")),
            (None, Some("/a/b"))
        );
    }
}
