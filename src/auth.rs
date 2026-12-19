//! CLI credential persistence + thin wrappers over [`internxt_core::auth`].
//!
//! Core deliberately does no filesystem I/O and leaves the terminal concerns
//! (2FA prompt, refresh warnings) to the front-end. This module owns *where and
//! how* credentials are stored (`~/.ixr/credentials`, CryptoJS-AES via core's
//! crypto) and injects the terminal callbacks, so the rest of the CLI can keep
//! calling `auth::*` unchanged.
//!
//! **Multi-account**: the file holds every logged-in account plus a pointer to
//! the active one ([`AccountsFile`]), not a single bare [`Credentials`]. `IXR_USER`
//! (see [`env_account_override`]) lets any command target a specific account for
//! that invocation only, without changing which one is active.

use anyhow::{anyhow, Result};
use internxt_core::crypto;
use internxt_core::models::{Credentials, WorkspaceContext};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The CLI's data directory (`~/.ixr`). Separate from the official CLI's
/// `~/.internxt-cli` — the two don't share credentials.
pub fn data_dir() -> PathBuf {
    dirs::home_dir().expect("no home dir").join(".ixr")
}

/// The credentials file (`~/.ixr/credentials`). Holds every logged-in account.
#[cfg(all(test, unix))]
pub fn credentials_file() -> PathBuf {
    data_dir().join(CREDENTIALS_NAME)
}

/// On-disk container: every logged-in account, keyed by email, plus which one
/// is active. Encrypted as a whole with the same CryptoJS-AES scheme a bare
/// `Credentials` used to be stored with.
#[derive(Serialize, Deserialize, Default)]
struct AccountsFile {
    active: Option<String>,
    accounts: BTreeMap<String, Credentials>,
}

const CREDENTIALS_NAME: &str = "credentials";
/// Sidecar advisory-lock file serializing every read-modify-write of the
/// credentials file across processes. Never deleted (deleting a lock file
/// lets two processes end up holding locks on different inodes).
const LOCK_NAME: &str = "credentials.lock";

fn read_accounts_file() -> Result<AccountsFile> {
    read_accounts_file_in(&data_dir())
}

/// Lock-free read: writers replace the file by atomic rename, so a reader
/// always sees one complete version.
fn read_accounts_file_in(dir: &Path) -> Result<AccountsFile> {
    let encrypted = match std::fs::read_to_string(dir.join(CREDENTIALS_NAME)) {
        Ok(s) => s,
        Err(_) => return Ok(AccountsFile::default()),
    };
    let plain = crypto::decrypt_text(&encrypted)?;
    Ok(serde_json::from_str(&plain)?)
}

/// Create `dir` owner-only (0700 on Unix from the moment it exists, not
/// chmod'ed afterwards), and tighten it if it already existed. The
/// "encryption" is a static app secret (obfuscation, not a real
/// confidentiality boundary), so file/dir permissions are what actually keeps
/// other local users out of session tokens and mnemonics.
fn ensure_private_dir(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700);
        builder.create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    builder.create(dir)?;
    Ok(())
}

/// Open (creating 0600 on Unix) a file for writing in the credentials dir.
fn open_private(path: &Path, create_new: bool) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if create_new {
        opts.create_new(true);
    } else {
        opts.create(true).truncate(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// The single read-modify-write primitive every writer goes through: take an
/// exclusive advisory lock on the sidecar lock file, read the file *as it is
/// now*, let `f` change it, write it back, release. `f` must stay short and
/// never do network I/O (other writers block on the lock meanwhile). If `f`
/// errors nothing is written.
fn update_accounts<T>(f: impl FnOnce(&mut AccountsFile) -> Result<T>) -> Result<T> {
    update_accounts_in(&data_dir(), f)
}

fn update_accounts_in<T>(dir: &Path, f: impl FnOnce(&mut AccountsFile) -> Result<T>) -> Result<T> {
    ensure_private_dir(dir)?;
    let lock = open_private(&dir.join(LOCK_NAME), false)?;
    lock.lock()?;
    let mut file = read_accounts_file_in(dir)?;
    let out = f(&mut file)?;
    write_accounts_file_in(dir, &file)?;
    // Unlocked when `lock` drops (also on the error paths above).
    Ok(out)
}

#[cfg(all(test, unix))]
fn write_accounts_file(file: &AccountsFile) -> Result<()> {
    let dir = data_dir();
    ensure_private_dir(&dir)?;
    write_accounts_file_in(&dir, file)
}

/// Replace the credentials file with `file` (or remove it when no account is
/// left). Callers hold the lock (see [`update_accounts_in`]). Written to a
/// per-write unique temp file (created 0600, fsync'ed) and renamed over the
/// target, so the file is never seen half-written.
fn write_accounts_file_in(dir: &Path, file: &AccountsFile) -> Result<()> {
    let path = dir.join(CREDENTIALS_NAME);
    if file.accounts.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    let plain = serde_json::to_string(file)?;
    let encrypted = crypto::encrypt_text(&plain);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("{CREDENTIALS_NAME}.{}.{seq}.tmp", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = open_private(&tmp, true)?;
        f.write_all(encrypted.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn no_longer_logged_in(email: &str) -> anyhow::Error {
    anyhow!("Account {email} is no longer logged in (logged out elsewhere?). Run `ixr login` again.")
}

/// Every logged-in account's email, sorted.
pub fn list_accounts() -> Result<Vec<String>> {
    Ok(read_accounts_file()?.accounts.into_keys().collect())
}

/// The active account's email. Falls back to "the only stored account" when
/// the pointer is unset but exactly one account exists.
pub fn active_account_email() -> Result<Option<String>> {
    let file = read_accounts_file()?;
    if let Some(active) = file.active.filter(|e| file.accounts.contains_key(e)) {
        return Ok(Some(active));
    }
    if file.accounts.len() == 1 {
        return Ok(file.accounts.into_keys().next());
    }
    Ok(None)
}

/// Set the active account. Errors if it isn't a stored account.
pub fn set_active_account(email: &str) -> Result<()> {
    update_accounts(|file| {
        if !file.accounts.contains_key(email) {
            return Err(anyhow!("Account {email} is not logged in."));
        }
        file.active = Some(email.to_string());
        Ok(())
    })
}

/// Save credentials and make that account the active one. Only `login` should
/// use this (via [`save_login_credentials`]); everything that merely updates an
/// existing account (token refresh, `workspaces use`/`unset`) goes through
/// [`save_refreshed_credentials`] / [`set_account_workspace`] so acting under
/// `IXR_USER` never moves the active pointer.
pub fn save_credentials(creds: &Credentials) -> Result<()> {
    update_accounts(|file| {
        file.accounts.insert(creds.user.email.clone(), creds.clone());
        file.active = Some(creds.user.email.clone());
        Ok(())
    })
}

/// Add/overwrite an account's credentials without touching which account is
/// active. Only for a *fresh login* (the `IXR_USER`-scoped auto-login path),
/// so acting on a non-active account never silently steals "active" from
/// whatever the user is actually working in. Updates of an existing account
/// must not use this: they would re-add an account logged out meanwhile.
pub fn save_account_credentials_only(creds: &Credentials) -> Result<()> {
    update_accounts(|file| {
        file.accounts.insert(creds.user.email.clone(), creds.clone());
        Ok(())
    })
}

/// Persist the result of a token refresh into the account's *current* stored
/// entry (active pointer untouched): the user token, and the workspace token
/// only if the entry still points at the same workspace — a workspace
/// selected or unset since `refreshed` was read is kept. An account removed
/// meanwhile (`logout` elsewhere) is not re-added: the write is dropped and
/// this errors.
pub fn save_refreshed_credentials(refreshed: &Credentials) -> Result<()> {
    update_accounts(|file| merge_refreshed(file, refreshed))
}

fn merge_refreshed(file: &mut AccountsFile, refreshed: &Credentials) -> Result<()> {
    let email = &refreshed.user.email;
    let entry = file
        .accounts
        .get_mut(email)
        .ok_or_else(|| no_longer_logged_in(email))?;
    entry.token = refreshed.token.clone();
    let ws_id = |c: &Credentials| c.workspace.as_ref().map(|w| w.id.clone());
    if ws_id(entry) == ws_id(refreshed) {
        entry.workspace = refreshed.workspace.clone();
    }
    Ok(())
}

/// `workspaces use`/`unset`: change only this account's stored workspace
/// selection (active pointer and other accounts untouched). Errors, writing
/// nothing, if the account was logged out meanwhile.
pub fn set_account_workspace(email: &str, workspace: Option<WorkspaceContext>) -> Result<()> {
    update_accounts(|file| {
        let entry = file
            .accounts
            .get_mut(email)
            .ok_or_else(|| no_longer_logged_in(email))?;
        entry.workspace = workspace;
        Ok(())
    })
}

/// Remove a stored account. Clears the active pointer if it pointed there.
pub fn remove_account(email: &str) -> Result<()> {
    update_accounts(|file| {
        remove_from(file, email);
        Ok(())
    })
}

fn remove_from(file: &mut AccountsFile, email: &str) {
    file.accounts.remove(email);
    if file.active.as_deref() == Some(email) {
        file.active = None;
    }
}

/// Every stored account's credentials (used by `logout --all` to invalidate
/// each session server-side before clearing them all).
pub fn all_credentials() -> Result<Vec<Credentials>> {
    Ok(read_accounts_file()?.accounts.into_values().collect())
}

/// Remove every stored account.
pub fn clear_all_accounts() -> Result<()> {
    // Under the lock too, so a writer mid-update can't put its copy back.
    update_accounts(|file| {
        *file = AccountsFile::default();
        Ok(())
    })
}

/// Decide how to persist a fresh login when a *different* account may already
/// be active: same account (re-auth/refresh) just overwrites; a different
/// active account needs an explicit `add` or `replace` (flags, or an
/// interactive prompt when neither is given).
pub fn save_login_credentials(creds: &Credentials, add: bool, replace: bool) -> Result<()> {
    let new_email = &creds.user.email;
    let active = active_account_email()?;
    match active {
        Some(active) if active.eq_ignore_ascii_case(new_email) => save_credentials(creds),
        Some(active) => {
            let do_replace = if replace {
                true
            } else if add {
                false
            } else if crate::output::is_non_interactive() {
                return Err(anyhow!(
                    "Already logged in as {active}. Use --add to add {new_email} as another account, or --replace to log out {active} and replace it."
                ));
            } else {
                prompt_add_or_replace(&active, new_email)?
            };
            // One locked update, so no other writer sees the in-between state.
            update_accounts(|file| {
                if do_replace {
                    remove_from(file, &active);
                }
                file.accounts.insert(new_email.clone(), creds.clone());
                file.active = Some(new_email.clone());
                Ok(())
            })
        }
        None => save_credentials(creds),
    }
}

/// Interactive add-vs-replace picker (errors in json / non-interactive mode,
/// handled by the caller before this is reached).
fn prompt_add_or_replace(active_email: &str, new_email: &str) -> Result<bool> {
    let s = crate::output::prompt_line(
        &format!(
            "Already logged in as {active_email}.\n[A]dd {new_email} as another account, or [R]eplace {active_email}? (a/r) "
        ),
        "--add or --replace",
    )?;
    Ok(matches!(s.to_lowercase().as_str(), "r" | "replace"))
}

/// Target account for this invocation: `IXR_USER` overrides the active
/// account for this command only (never persisted).
fn env_account_override() -> Option<String> {
    std::env::var("IXR_USER")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Read the resolved account's stored credentials (plain, non-refreshing).
/// Used by `whoami`/`logout`, which handle "not logged in" specially.
pub fn read_credentials() -> Result<Credentials> {
    let file = read_accounts_file()?;
    let email = env_account_override()
        .or(active_account_email()?)
        .ok_or_else(|| anyhow!("Not logged in. Run `ixr login` first."))?;
    file.accounts
        .get(&email)
        .cloned()
        .ok_or_else(|| anyhow!("Account {email} is not logged in."))
}

/// `IXR_NO_PERSIST` (used together with `IXR_USER`): don't persist anything for
/// this invocation — not the `IXR_PASSWORD` auto-login result, not a refreshed
/// token. The account exists only in memory for this one command.
fn env_no_persist() -> bool {
    std::env::var("IXR_NO_PERSIST").is_ok()
}

/// Whether this invocation must leave the credentials file untouched: the
/// `IXR_USER` + `IXR_NO_PERSIST` pairing [`get_auth_details`] honours. Commands
/// that write account state themselves (`workspaces use`/`unset`, `whoami`)
/// check this too.
pub fn no_persist() -> bool {
    env_account_override().is_some() && env_no_persist()
}

/// `IXR_WORKSPACE_ID`: mirrors upstream's docker-entrypoint `INXT_WORKSPACE_ID`, but
/// scoped to this invocation only instead of persisting via `workspaces use`.
/// Never written to disk.
fn env_workspace_override() -> Option<String> {
    std::env::var("IXR_WORKSPACE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Refreshing credential accessor: resolve the target account (`IXR_USER`, else
/// the active one), auto-login it via `IXR_PASSWORD`/`IXR_TWOFACTORCODE`/
/// `IXR_OTPTOKEN` if it's an `IXR_USER` override with no stored session yet, let
/// core validate/refresh the token, persist back when it changed, and route
/// core's best-effort warnings to the human status stream. Use at the start of
/// any command that talks to the API.
///
/// With `IXR_USER` + `IXR_NO_PERSIST` both set, nothing this call learns or
/// refreshes is written to disk — the account lives only for this invocation.
///
/// If `IXR_WORKSPACE_ID` is set and differs from the persisted workspace (if
/// any), it overrides `creds.workspace` for this call only — never persisted,
/// never changes what `workspaces use` left active.
pub async fn get_auth_details() -> Result<Credentials> {
    let env_override = env_account_override();
    let no_persist = no_persist();
    let email = match env_override.clone().or(active_account_email()?) {
        Some(e) => e,
        None => return Err(anyhow!("Not logged in. Run `ixr login` first.")),
    };

    let creds = match read_accounts_file()?.accounts.get(&email).cloned() {
        Some(c) => c,
        None if env_override.is_some() => {
            let password = std::env::var("IXR_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "Account {email} (from IXR_USER) is not logged in. Set IXR_PASSWORD to auto-login, or run `ixr login` first."
                    )
                })?;
            let tfa = std::env::var("IXR_TWOFACTORCODE").ok().filter(|s| !s.is_empty());
            let tfa_token = std::env::var("IXR_OTPTOKEN").ok().filter(|s| !s.is_empty());
            let creds = login(&email, &password, tfa.as_deref(), tfa_token.as_deref()).await?;
            if !no_persist {
                save_account_credentials_only(&creds)?;
            }
            creds
        }
        None => return Err(anyhow!("Account {email} is not logged in.")),
    };

    let (mut creds, changed) = internxt_core::auth::refresh_credentials(creds, |m| {
        crate::output::status(&format!("warning: {m}"))
    })
    .await
    .map_err(|e| anyhow!("{e} Run `ixr login` again."))?;
    if changed && !no_persist {
        save_refreshed_credentials(&creds)?;
    }

    if let Some(workspace_id) = env_workspace_override() {
        select_workspace(&mut creds, &workspace_id).await?;
    }
    Ok(creds)
}

/// Point `creds` at workspace `workspace_id` for this process only (never
/// persisted): a no-op when it already is, else rebuild the context from the
/// account's available workspaces (errors if it's no longer one of them).
async fn select_workspace(creds: &mut Credentials, workspace_id: &str) -> Result<()> {
    if creds.workspace.as_ref().map(|w| w.id.as_str()) != Some(workspace_id) {
        let resp = internxt_core::api::DriveApi::new()
            .get_workspaces(&creds.token)
            .await?;
        let workspaces = crate::workspaces::available_workspaces(&resp);
        creds.workspace =
            Some(crate::workspaces::build_context(creds, &workspaces, workspace_id).await?);
    }
    Ok(())
}

/// The identity a long-running session (`serve`/`mount`, `vpn proxy`) was
/// started as: the account and the workspace (or personal drive) its root
/// folder, caches and open handles belong to. Its periodic refresh re-resolves
/// exactly this, never "whatever is active now" — otherwise `accounts switch`,
/// `workspaces use|unset` or `logout` in another shell would silently swap the
/// identity of a running server underneath its state.
#[derive(Clone, Debug)]
pub struct PinnedIdentity {
    pub email: String,
    /// `None` = personal drive.
    pub workspace_id: Option<String>,
    /// Started under `IXR_USER` + `IXR_NO_PERSIST`: refresh from the in-memory
    /// session and never write the credentials file.
    no_persist: bool,
}

impl PinnedIdentity {
    /// Pin the identity of the session `creds` came from (the result of the
    /// startup [`get_auth_details`], so `IXR_USER`/`IXR_WORKSPACE_ID` are
    /// already applied).
    pub fn of(creds: &Credentials) -> Self {
        PinnedIdentity {
            email: creds.user.email.clone(),
            workspace_id: creds.workspace.as_ref().map(|w| w.id.clone()),
            no_persist: no_persist(),
        }
    }
}

/// The credentials a pinned refresh starts from: the pinned account's own
/// stored entry (whatever the active pointer says), or — under no-persist,
/// where nothing is ever written back — the last in-memory snapshot. A pinned
/// account that is no longer stored is an error, never a fallback.
fn pinned_base(file: &AccountsFile, pin: &PinnedIdentity, last: &Credentials) -> Result<Credentials> {
    if pin.no_persist {
        return Ok(last.clone());
    }
    file.accounts.get(&pin.email).cloned().ok_or_else(|| {
        anyhow!(
            "account {} is no longer logged in (logged out elsewhere?); not switching this session to another account. Restart it after logging in again.",
            pin.email
        )
    })
}

/// Refresh a long-running session's credentials for exactly `pin`'s account
/// and workspace, ignoring the active pointer, the persisted workspace and the
/// environment at refresh time. A refreshed token is persisted under the
/// pinned account's own entry (active pointer untouched) unless no-persist.
pub async fn refresh_pinned(pin: &PinnedIdentity, last: &Credentials) -> Result<Credentials> {
    let mut base = pinned_base(&read_accounts_file()?, pin, last)?;
    // A workspace persisted for this account after startup (or a different
    // one) isn't ours: refresh without it, so its token is neither refreshed
    // nor allowed to fail this refresh, and put it back when saving.
    let stored_ws = base.workspace.clone();
    let ws_pinned = stored_ws.as_ref().map(|w| w.id.as_str()) == pin.workspace_id.as_deref();
    if !ws_pinned {
        base.workspace = None;
    }
    let (mut creds, changed) = internxt_core::auth::refresh_credentials(base, |m| {
        crate::output::status(&format!("warning: {m}"))
    })
    .await
    .map_err(|e| anyhow!("{e} Run `ixr login` again."))?;
    if changed && !pin.no_persist {
        // `creds` has no workspace when it isn't ours, so the merge keeps
        // whatever workspace the entry holds by then; an account logged out
        // meanwhile errors instead of being re-added.
        save_refreshed_credentials(&creds)?;
    }
    if !ws_pinned && let Some(id) = &pin.workspace_id {
        select_workspace(&mut creds, id)
            .await
            .map_err(|e| anyhow!("workspace {id} this session was started in: {e:#}"))?;
    }
    Ok(creds)
}

/// Legacy email/password login. Prompts for the 2FA code on the terminal when the
/// account requires one and none was supplied (errors in non-interactive mode).
pub async fn login(
    email: &str,
    password: &str,
    tfa: Option<&str>,
    tfa_token: Option<&str>,
) -> Result<Credentials> {
    internxt_core::auth::login(email, password, tfa, tfa_token, prompt_2fa).await
}

fn prompt_2fa() -> Result<String> {
    if crate::output::is_non_interactive() {
        return Err(anyhow!("No value provided for required flag: twofactor"));
    }
    crate::output::prompt_line("What is your two-factor code? ", "twofactor")
}

/// Guards tests (here and in `drive_ops`'s test module) that mutate the
/// process-global `HOME` env var to sandbox `data_dir()`/`credentials_file()`
/// — without this, two such tests running on separate threads (cargo runs
/// unit tests in parallel by default) could stomp each other's `HOME`.
/// Tokio's `Mutex` rather than `std`'s: `drive_ops`'s tests are async and hold
/// this across `.await` points, which clippy (rightly) flags for a std guard.
#[cfg(all(test, unix))]
pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(all(test, unix))]
mod pinned_tests {
    use super::*;

    /// A JWT that is neither expired nor due for refresh (so core's
    /// `refresh_credentials` never touches the network) plus a valid mnemonic.
    fn jwt(tag: &str) -> String {
        use base64::Engine;
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!(
            "{}.{}.{tag}",
            b64(r#"{"alg":"HS256"}"#),
            b64(&format!(r#"{{"exp":{},"iat":{}}}"#, now + 30 * 86400, now))
        )
    }

    fn creds(email: &str, token_tag: &str) -> Credentials {
        serde_json::from_value(serde_json::json!({
            "token": jwt(token_tag),
            "user": {
                "email": email,
                "mnemonic": "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
                "bucket": "b", "bridge_user": "u", "user_id": "id", "root_folder_id": format!("root-{email}"),
            }
        }))
        .unwrap()
    }

    fn file_with(active: &str, accounts: &[Credentials]) -> AccountsFile {
        AccountsFile {
            active: Some(active.to_string()),
            accounts: accounts.iter().map(|c| (c.user.email.clone(), c.clone())).collect(),
        }
    }

    fn pin(email: &str, no_persist: bool) -> PinnedIdentity {
        PinnedIdentity { email: email.into(), workspace_id: None, no_persist }
    }

    #[test]
    fn base_is_the_pinned_account_not_the_active_one() {
        let a = creds("a@x", "sigA");
        let b = creds("b@x", "sigB");
        let file = file_with("b@x", &[a.clone(), b]);
        let got = pinned_base(&file, &pin("a@x", false), &a).unwrap();
        assert_eq!(got.user.email, "a@x");
    }

    #[test]
    fn removed_pinned_account_errors_instead_of_falling_back() {
        let a = creds("a@x", "sigA");
        let file = file_with("b@x", &[creds("b@x", "sigB")]);
        let err = pinned_base(&file, &pin("a@x", false), &a).unwrap_err();
        assert!(err.to_string().contains("a@x is no longer logged in"), "{err}");
    }

    #[test]
    fn no_persist_refreshes_the_in_memory_session() {
        let last = creds("a@x", "memory");
        let file = file_with("b@x", &[creds("a@x", "disk"), creds("b@x", "sigB")]);
        let got = pinned_base(&file, &pin("a@x", true), &last).unwrap();
        assert!(got.token.ends_with(".memory"));
    }

    /// End to end against a sandboxed file: another account active and a
    /// workspace persisted on the pinned account after startup — the refresh
    /// still yields the pinned account's personal drive, and leaves the file
    /// (active pointer included) alone. The later workspace's token is not a
    /// JWT: proof it isn't refreshed (that would hit the network and fail).
    #[tokio::test]
    async fn refresh_ignores_active_pointer_and_later_workspace_selection() {
        let _guard = ENV_LOCK.lock().await;
        let tmp_home = std::env::temp_dir().join(format!("ixr-pintest-{}", std::process::id()));
        std::fs::create_dir_all(&tmp_home).unwrap();
        unsafe {
            std::env::set_var("HOME", &tmp_home);
        }
        let a = creds("a@x", "sigA");
        let mut a_stored = a.clone();
        a_stored.workspace = Some(WorkspaceContext {
            id: "ws-later".into(),
            name: "later".into(),
            token: "t".into(),
            bucket: "wb".into(),
            network_user: "nu".into(),
            network_pass: "np".into(),
            mnemonic: "m".into(),
            root_folder_id: "ws-root".into(),
        });
        write_accounts_file(&file_with("b@x", &[a_stored, creds("b@x", "sigB")])).unwrap();
        let before = std::fs::read(credentials_file()).unwrap();

        let got = refresh_pinned(&pin("a@x", false), &a).await.unwrap();
        assert_eq!(got.user.email, "a@x");
        assert!(got.workspace.is_none(), "pinned personal drive");
        assert_eq!(std::fs::read(credentials_file()).unwrap(), before);
        assert_eq!(active_account_email().unwrap().as_deref(), Some("b@x"));

        std::fs::remove_dir_all(&tmp_home).ok();
    }
}

#[cfg(all(test, unix))]
mod perm_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_accounts_file_sets_owner_only_perms_even_under_permissive_umask() {
        let _guard = ENV_LOCK.blocking_lock();
        let tmp_home = std::env::temp_dir().join(format!("ixr-permtest-{}", std::process::id()));
        std::fs::create_dir_all(&tmp_home).unwrap();
        unsafe {
            std::env::set_var("HOME", &tmp_home);
        }

        // Simulate a permissive process umask (022 still leaves group/world
        // readable-ish; use 000 to prove chmod, not umask, is doing the work).
        let old_umask = unsafe { libc_umask(0) };

        let creds: Credentials = serde_json::from_str(
            r#"{"token":"t","user":{"email":"test@example.com","mnemonic":"m","bucket":"b","bridge_user":"u","user_id":"id","root_folder_id":"root"}}"#,
        )
        .unwrap();
        save_credentials(&creds).unwrap();

        unsafe { libc_umask(old_umask) };

        let dir_mode = std::fs::metadata(data_dir()).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(credentials_file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "dir perms");
        assert_eq!(file_mode, 0o600, "file perms");

        std::fs::remove_dir_all(&tmp_home).ok();
    }

    unsafe extern "C" {
        #[link_name = "umask"]
        fn libc_umask(mask: u32) -> u32;
    }
}

/// The accounts-file store itself, against a private temp dir (no `HOME`
/// rewriting, so these run in parallel with everything else).
#[cfg(test)]
mod store_tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ixr-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn creds(email: &str, token: &str) -> Credentials {
        serde_json::from_value(serde_json::json!({
            "token": token,
            "user": {
                "email": email, "mnemonic": "m", "bucket": "b", "bridge_user": "u",
                "user_id": "id", "root_folder_id": "root",
            }
        }))
        .unwrap()
    }

    /// Many concurrent read-modify-writes (separate lock handles, as separate
    /// processes would have): none fails and none is lost.
    #[test]
    fn concurrent_updates_all_land() {
        let dir = tmp_dir("concurrent");
        const THREADS: usize = 16;
        const ROUNDS: usize = 20;
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let dir = &dir;
                s.spawn(move || {
                    let email = format!("u{t}@x");
                    for r in 0..ROUNDS {
                        update_accounts_in(dir, |f| {
                            f.accounts.insert(email.clone(), creds(&email, &format!("tok{r}")));
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });
        let file = read_accounts_file_in(&dir).unwrap();
        assert_eq!(file.accounts.len(), THREADS);
        for (email, c) in &file.accounts {
            assert_eq!(c.token, format!("tok{}", ROUNDS - 1), "{email}");
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A refresh computed before a logout must not bring the account back.
    #[test]
    fn refresh_of_removed_account_does_not_readd_it() {
        let dir = tmp_dir("refresh-removed");
        update_accounts_in(&dir, |f| {
            f.accounts.insert("a@x".into(), creds("a@x", "old"));
            f.accounts.insert("b@x".into(), creds("b@x", "b"));
            Ok(())
        })
        .unwrap();
        let stale = creds("a@x", "new");
        update_accounts_in(&dir, |f| {
            remove_from(f, "a@x");
            Ok(())
        })
        .unwrap();
        let err = update_accounts_in(&dir, |f| merge_refreshed(f, &stale)).unwrap_err();
        assert!(err.to_string().contains("a@x is no longer logged in"), "{err}");
        let file = read_accounts_file_in(&dir).unwrap();
        assert!(!file.accounts.contains_key("a@x"));
        assert!(file.accounts.contains_key("b@x"));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A refresh keeps a workspace selected/unset after it read the entry.
    #[test]
    fn refresh_keeps_a_later_workspace_change() {
        let mut file = AccountsFile::default();
        let mut stored = creds("a@x", "old");
        stored.workspace = Some(WorkspaceContext {
            id: "ws".into(),
            name: "n".into(),
            token: "wt".into(),
            bucket: "wb".into(),
            network_user: "nu".into(),
            network_pass: "np".into(),
            mnemonic: "m".into(),
            root_folder_id: "r".into(),
        });
        file.accounts.insert("a@x".into(), stored);
        merge_refreshed(&mut file, &creds("a@x", "new")).unwrap();
        let entry = &file.accounts["a@x"];
        assert_eq!(entry.token, "new");
        assert_eq!(entry.workspace.as_ref().map(|w| w.id.as_str()), Some("ws"));
    }

    #[cfg(unix)]
    #[test]
    fn store_files_and_dir_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp_dir("modes");
        update_accounts_in(&dir, |f| {
            f.accounts.insert("a@x".into(), creds("a@x", "t"));
            Ok(())
        })
        .unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(CREDENTIALS_NAME)), 0o600);
        assert_eq!(mode(&dir.join(LOCK_NAME)), 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }
}
