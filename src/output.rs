//! Global output mode. Mirrors oclif's `--json`: in JSON mode every command
//! prints a single JSON object on success (and on error) and suppresses the
//! human-readable status/progress chatter.

use indicatif::{ProgressBar, ProgressStyle};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Adapts an indicatif [`ProgressBar`] to core's [`internxt_core::ProgressSink`],
/// so the streaming transfer primitives can drive the terminal bar without
/// depending on indicatif.
struct BarSink(ProgressBar);

impl internxt_core::ProgressSink for BarSink {
    fn inc(&self, bytes: u64) {
        self.0.inc(bytes);
    }
}

/// Wrap a progress bar as a shared [`internxt_core::ProgressSink`] to hand to a
/// core transfer. Clones the bar handle (cheap; shares the underlying state).
pub fn bar_sink(pb: &ProgressBar) -> Arc<dyn internxt_core::ProgressSink> {
    Arc::new(BarSink(pb.clone()))
}

/// Progress for a transfer that may be retried: each attempt reports through
/// its own sink ([`Self::attempt`]), and [`Self::rewind`] takes everything the
/// current attempt reported back off the shared bar and cuts that attempt
/// off, so progress a cancelled multipart task reports late can't leak in.
pub struct CountingSink {
    pb: ProgressBar,
    current: std::sync::Mutex<Option<Arc<AttemptSink>>>,
}

pub struct AttemptSink {
    pb: ProgressBar,
    /// (still counting, bytes reported)
    state: std::sync::Mutex<(bool, u64)>,
}

impl CountingSink {
    pub fn new(pb: &ProgressBar) -> Arc<Self> {
        Arc::new(CountingSink { pb: pb.clone(), current: std::sync::Mutex::new(None) })
    }

    /// A fresh sink for the next attempt.
    pub fn attempt(&self) -> Arc<dyn internxt_core::ProgressSink> {
        let s = Arc::new(AttemptSink { pb: self.pb.clone(), state: std::sync::Mutex::new((true, 0)) });
        *self.current.lock().unwrap() = Some(s.clone());
        s
    }

    /// Remove everything the current attempt reported from the bar.
    pub fn rewind(&self) {
        if let Some(s) = self.current.lock().unwrap().take() {
            let mut st = s.state.lock().unwrap();
            st.0 = false;
            self.pb.dec(st.1);
            st.1 = 0;
        }
    }
}

impl internxt_core::ProgressSink for AttemptSink {
    fn inc(&self, bytes: u64) {
        let mut st = self.state.lock().unwrap();
        if st.0 {
            st.1 += bytes;
            self.pb.inc(bytes);
        }
    }
}

static JSON: AtomicBool = AtomicBool::new(false);
static NON_INTERACTIVE: AtomicBool = AtomicBool::new(false);
static NO_TIMEOUT: AtomicBool = AtomicBool::new(false);

pub fn set_json(v: bool) {
    JSON.store(v, Ordering::Relaxed);
}

pub fn is_json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// Non-interactive mode (`-x`/`--non-interactive`): the CLI never prompts for
/// input and errors out instead when a required value is missing.
pub fn set_non_interactive(v: bool) {
    NON_INTERACTIVE.store(v, Ordering::Relaxed);
}

pub fn is_non_interactive() -> bool {
    NON_INTERACTIVE.load(Ordering::Relaxed)
}

/// `--no-timeout`/`IXR_NO_TIMEOUTS`: disable the idle-read timeout on network
/// transfers, so a slow `--stdin` producer or `--stdout` consumer can't trip
/// a false timeout on an otherwise-healthy upload/download. Read by
/// `crate::net_client::network_api`, which every transfer call site goes
/// through instead of `NetworkApi::new` directly.
pub fn set_no_timeout(v: bool) {
    NO_TIMEOUT.store(v, Ordering::Relaxed);
}

pub fn no_timeout() -> bool {
    NO_TIMEOUT.load(Ordering::Relaxed)
}

/// Terminal success output: the JSON object in JSON mode, else the human line.
pub fn emit(human: &str, json: Value) {
    if is_json() {
        println!("{}", serde_json::to_string(&json).unwrap_or_default());
    } else {
        println!("{human}");
    }
}

/// Transient status / progress line — suppressed entirely in JSON mode.
pub fn status(msg: &str) {
    if !is_json() {
        println!("{msg}");
    }
}

/// Status line on stderr — for commands whose stdout carries binary data
/// (e.g. `download-file --stdout`). Suppressed in JSON mode like `status`.
pub fn status_err(msg: &str) {
    if !is_json() {
        eprintln!("{msg}");
    }
}

/// Writes interactive prompt text (no newline added): stdout normally, stderr
/// in JSON mode so stdout carries only the JSON document.
pub fn prompt_text(msg: &str) {
    use std::io::Write;
    if is_json() {
        eprint!("{msg}");
        std::io::stderr().flush().ok();
    } else {
        print!("{msg}");
        std::io::stdout().flush().ok();
    }
}

/// Prompts (see [`prompt_text`]) and reads one trimmed line from stdin. Stdin
/// at EOF (nothing piped, `</dev/null`) is an error naming `flag`, not "".
pub fn prompt_line(msg: &str, flag: &str) -> anyhow::Result<String> {
    prompt_text(msg);
    let mut s = String::new();
    if std::io::stdin().read_line(&mut s)? == 0 {
        return Err(anyhow::anyhow!("No value provided for required flag: {flag}"));
    }
    Ok(s.trim().to_string())
}

/// Prompts for a password: on the terminal without echo when stdin is one,
/// else (piped input) like [`prompt_line`], keeping inner/edge spaces.
pub fn prompt_password(msg: &str, flag: &str) -> anyhow::Result<String> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Ok(rpassword::prompt_password(msg)?);
    }
    prompt_text(msg);
    let mut s = String::new();
    if std::io::stdin().read_line(&mut s)? == 0 {
        return Err(anyhow::anyhow!("No value provided for required flag: {flag}"));
    }
    Ok(s.trim_end_matches(['\r', '\n']).to_string())
}

/// A byte-oriented progress bar for transfers, drawn on stderr (so it never
/// pollutes piped stdout data). Returns a hidden bar in JSON mode. `verb` is the
/// leading label, e.g. "Uploading" / "Downloading".
pub fn progress_bar(total: u64, verb: &str) -> ProgressBar {
    if is_json() {
        return ProgressBar::hidden();
    }
    let pb = ProgressBar::new(total);
    pb.set_style(
        ProgressStyle::with_template(
            "{msg} [{bar:30.cyan/blue}] {percent:>3}% {bytes}/{total_bytes} ({binary_bytes_per_sec}, ETA {eta})",
        )
        .unwrap()
        .progress_chars("=>-"),
    );
    pb.set_message(verb.to_string());
    pb
}

/// Terminal error output as a JSON object (used by main's error handler), with
/// an optional machine-readable `code` (upstream adds `code: "CLIENT_VERSION_UNSUPPORTED"`
/// to its JSON errors).
pub fn emit_error_with_code(message: &str, code: Option<&str>) {
    let mut v = serde_json::json!({ "success": false, "message": message });
    if let Some(code) = code {
        v["code"] = serde_json::Value::from(code);
    }
    println!("{}", serde_json::to_string(&v).unwrap_or_default());
}

/// Whether `err` is Internxt refusing this client's version
/// (`errorCode: CLIENT_VERSION_UNSUPPORTED`). Retrying cannot help, and the
/// session is still valid, so callers stop instead of retrying and never treat
/// it as a credentials problem.
pub fn is_version_unsupported(err: &anyhow::Error) -> bool {
    internxt_core::error::is_client_version_unsupported(err)
}

/// The message and JSON `code` for a command's fatal error. A version refusal
/// gets an explanation instead of the raw HTTP error (upstream
/// `ClientVersionUnsupportedError`).
pub fn describe_fatal(err: &anyhow::Error) -> (String, Option<&'static str>) {
    if !is_version_unsupported(err) {
        return (format!("{err:#}"), None);
    }
    let detail = err
        .chain()
        .filter_map(|e| e.downcast_ref::<internxt_core::ApiError>())
        .find_map(|e| e.detail().map(str::to_string));
    let mut msg = String::from("Internxt no longer accepts this client version.");
    if let Some(d) = detail {
        msg.push_str(&format!(" [{d}]"));
    }
    msg.push_str(&format!(
        " Installed: ixr {}. Update with `ixr update` and try again; your login is kept.",
        env!("CARGO_PKG_VERSION")
    ));
    (msg, Some(internxt_core::error::CLIENT_VERSION_UNSUPPORTED))
}

#[cfg(test)]
mod tests {
    use super::describe_fatal;
    use internxt_core::ApiError;

    #[test]
    fn version_refusal_gets_explained_and_coded() {
        let e = anyhow::Error::new(ApiError::new(
            "getFolderMeta",
            http::StatusCode::FORBIDDEN,
            r#"{"message":"Please update","errorCode":"CLIENT_VERSION_UNSUPPORTED"}"#,
        ));
        let (msg, code) = describe_fatal(&e);
        assert_eq!(code, Some("CLIENT_VERSION_UNSUPPORTED"));
        assert!(msg.contains("no longer accepts this client version"), "{msg}");
        assert!(msg.contains("[Please update]"), "{msg}");
        assert!(msg.contains("your login is kept"), "{msg}");
    }

    #[test]
    fn other_errors_print_as_before() {
        let (msg, code) = describe_fatal(&anyhow::anyhow!("File not found: x").context("upload"));
        assert_eq!(code, None);
        assert_eq!(msg, "upload: File not found: x");
    }
}
