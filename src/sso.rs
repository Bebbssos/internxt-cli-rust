//! Native SSO callback transport + front-end. Implements core's
//! [`internxt_core::sso::SsoCallbackServer`] with a temporary local axum HTTP
//! server, and drives the flow: prints the login URL, opens the browser, and
//! reports progress. All the axum / tokio-net bits live here (not in core) so
//! core stays portable.
//!
//! The universal-link protocol has no state/nonce: the web app is only given
//! `redirectUri` (mirroring upstream's `http://<host>:<port>/callback`) and calls
//! it back with `mnemonic`/`newToken`/`privateKey`, so there is nothing to
//! round-trip and check. What can be hardened is: the listener binds loopback
//! unless `--host` explicitly names another interface, only `GET /callback` is
//! routed, the `Host` header must be the redirect URI's authority (blocks DNS
//! rebinding from a web page), and a callback without a complete, decodable
//! payload is rejected while the CLI keeps waiting. The wait is bounded by
//! [`LOGIN_TIMEOUT_ENV`] and Ctrl-C cancels it cleanly.

use anyhow::{anyhow, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

use axum::{
    extract::{Query, State},
    http::{header::HOST, HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};

use internxt_core::models::Credentials;
use internxt_core::sso::{self, SsoCallback, SsoCallbackServer};

/// Env var: how long (seconds) to wait for the browser to complete the login.
/// `0` waits forever.
const LOGIN_TIMEOUT_ENV: &str = "IXR_LOGIN_TIMEOUT";
const DEFAULT_LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Raw callback query params. Each value is base64 of the cleartext.
#[derive(serde::Deserialize)]
struct CallbackParams {
    mnemonic: Option<String>,
    #[serde(rename = "newToken")]
    new_token: Option<String>,
    #[serde(rename = "privateKey")]
    private_key: Option<String>,
}

struct CallbackState {
    sender: Mutex<Option<oneshot::Sender<SsoCallback>>>,
    /// Lower-cased `host:port` values the `Host` header may carry.
    allowed_hosts: Vec<String>,
}

/// A local HTTP server (axum) that receives the SSO callback on `/callback`.
struct NativeCallbackServer {
    redirect_uri: String,
    rx: oneshot::Receiver<SsoCallback>,
    shutdown_tx: oneshot::Sender<()>,
    server_handle: tokio::task::JoinHandle<()>,
    timeout: Option<Duration>,
}

/// Where to bind for a given `--host`: loopback for loopback names (the
/// default), the address itself for an IP literal (`0.0.0.0` = every
/// interface, an explicit opt-in for cross-device logins), and every interface
/// for any other hostname, which can only mean a browser on another device.
fn bind_ip(host: &str) -> IpAddr {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return IpAddr::V4(Ipv4Addr::LOCALHOST);
    }
    match bare.parse::<IpAddr>() {
        Ok(ip) => ip,
        Err(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

/// `Host` header values accepted for a redirect URI on `host:port`: that
/// authority, plus the other loopback spellings when it is loopback.
fn allowed_hosts(host: &str, port: u16) -> Vec<String> {
    let mut v = vec![format!("{}:{port}", host.to_ascii_lowercase())];
    if bind_ip(host).is_loopback() {
        for h in ["127.0.0.1", "localhost", "[::1]"] {
            let a = format!("{h}:{port}");
            if !v.contains(&a) {
                v.push(a);
            }
        }
    }
    v
}

fn host_allowed(headers: &HeaderMap, allowed: &[String]) -> bool {
    headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| allowed.iter().any(|a| a.eq_ignore_ascii_case(h)))
}

/// Checks a callback carries what core needs: all three params present,
/// base64 of UTF-8, and a valid mnemonic. Deliberately no stricter than core's
/// own decoding, so a genuine login is never rejected here.
fn validate_callback(cb: &SsoCallback) -> std::result::Result<(), &'static str> {
    if !sso::callback_ok(cb) {
        return Err("missing mnemonic, newToken or privateKey");
    }
    let decode = |v: &Option<String>| -> Option<String> {
        String::from_utf8(B64.decode(v.as_deref()?).ok()?).ok()
    };
    let mnemonic = decode(&cb.mnemonic).ok_or("mnemonic is not valid base64")?;
    decode(&cb.new_token).ok_or("newToken is not valid base64")?;
    decode(&cb.private_key).ok_or("privateKey is not valid base64")?;
    if !internxt_core::crypto::validate_mnemonic(&mnemonic) {
        return Err("mnemonic is invalid");
    }
    Ok(())
}

impl NativeCallbackServer {
    /// Binds the callback server. `host` is the address the browser uses to reach
    /// this machine; it builds the redirect URI and picks the bind address (see
    /// [`bind_ip`] — loopback unless another interface is named). `port` fixes
    /// the callback port; a random free port is used when omitted.
    async fn bind(host: &str, port: Option<u16>, timeout: Option<Duration>) -> Result<Self> {
        let ip = bind_ip(host);
        if !ip.is_loopback() {
            crate::output::status_err(&format!(
                "warning: the login callback server is reachable from other machines ({ip}) because --host is {host}"
            ));
        }
        let bind = SocketAddr::new(ip, port.unwrap_or(0));
        let listener = tokio::net::TcpListener::bind(bind)
            .await
            .map_err(|e| anyhow!("failed to start local login server on {bind}: {e}"))?;
        let actual_port = listener.local_addr()?.port();

        let (tx, rx) = oneshot::channel::<SsoCallback>();
        let state = Arc::new(CallbackState {
            sender: Mutex::new(Some(tx)),
            allowed_hosts: allowed_hosts(host, actual_port),
        });

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server = axum::serve(listener, router(state)).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        let server_handle = tokio::spawn(async move {
            let _ = server.await;
        });

        Ok(Self {
            redirect_uri: format!("http://{host}:{actual_port}/callback"),
            rx,
            shutdown_tx,
            server_handle,
            timeout,
        })
    }
}

fn router(state: Arc<CallbackState>) -> Router {
    Router::new().route("/callback", get(callback)).with_state(state)
}

impl SsoCallbackServer for NativeCallbackServer {
    fn redirect_uri(&self) -> String {
        self.redirect_uri.clone()
    }

    fn wait(self) -> impl Future<Output = Result<SsoCallback>> + Send {
        async move {
            let timeout = self.timeout;
            let received = async {
                self.rx
                    .await
                    .map_err(|_| anyhow!("login server closed before receiving a response"))
            };
            let expired = async {
                match timeout {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending().await,
                }
            };
            let res = tokio::select! {
                r = received => r,
                _ = expired => Err(anyhow!(
                    "Timed out after {}s waiting for the browser login. Run the login again (set {LOGIN_TIMEOUT_ENV} to wait longer).",
                    timeout.map_or(0, |d| d.as_secs())
                )),
                _ = tokio::signal::ctrl_c() => Err(anyhow!("Login cancelled.")),
            };
            let _ = self.shutdown_tx.send(());
            let _ = self.server_handle.await;
            res
        }
    }
}

/// Callback handler: checks the request, hands a well-formed payload to the
/// waiting task and redirects the browser to the web app's success page. A bad
/// request is answered with an error and leaves the login waiting.
async fn callback(
    State(state): State<Arc<CallbackState>>,
    headers: HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Response {
    if !host_allowed(&headers, &state.allowed_hosts) {
        return (StatusCode::BAD_REQUEST, "Unexpected Host header.\n").into_response();
    }
    let cb = SsoCallback {
        mnemonic: params.mnemonic,
        new_token: params.new_token,
        private_key: params.private_key,
    };
    if let Err(why) = validate_callback(&cb) {
        crate::output::status_err(&format!(
            "Ignored an invalid login callback ({why}); still waiting..."
        ));
        let drive = internxt_core::config::drive_web_url();
        let body = format!(
            "Login callback rejected: {why}. The CLI is still waiting; retry the login at {drive}.\n"
        );
        return (StatusCode::BAD_REQUEST, body).into_response();
    }

    // Deliver to the waiting task (first valid callback wins).
    if let Some(tx) = state.sender.lock().unwrap().take() {
        let _ = tx.send(cb);
    }

    let drive = internxt_core::config::drive_web_url();
    Redirect::to(&format!("{drive}/auth-link-ok")).into_response()
}

/// [`LOGIN_TIMEOUT_ENV`] as a wait limit (`None` = forever).
fn login_timeout() -> Result<Option<Duration>> {
    match std::env::var(LOGIN_TIMEOUT_ENV) {
        Err(_) => Ok(Some(DEFAULT_LOGIN_TIMEOUT)),
        Ok(v) => match v.trim().parse::<u64>() {
            Ok(0) => Ok(None),
            Ok(s) => Ok(Some(Duration::from_secs(s))),
            Err(_) => Err(anyhow!("{LOGIN_TIMEOUT_ENV} must be a number of seconds, got {v:?}")),
        },
    }
}

/// Runs the web-based SSO login and returns credentials. Opens the browser at the
/// URL core hands back (and prints it as a fallback; on stderr under `--json`,
/// so stdout carries only the final JSON document).
pub async fn login(host: Option<&str>, port: Option<u16>) -> Result<Credentials> {
    let host = host.unwrap_or("127.0.0.1");
    let server = NativeCallbackServer::bind(host, port, login_timeout()?).await?;
    sso::login(server, |url| {
        crate::output::status("Opening browser for login...");
        crate::output::status("If the browser doesn't open automatically, visit:");
        if crate::output::is_json() {
            eprintln!("{}", serde_json::json!({ "loginUrl": url }));
        } else {
            println!("{url}");
        }
        if open::that(url).is_err() {
            crate::output::status_err("warning: could not open browser automatically.");
        }
        crate::output::status("Waiting for authentication...");
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const MNEMONIC: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn cb(m: Option<&str>, t: Option<&str>, p: Option<&str>) -> SsoCallback {
        SsoCallback {
            mnemonic: m.map(|s| B64.encode(s)),
            new_token: t.map(|s| B64.encode(s)),
            private_key: p.map(|s| B64.encode(s)),
        }
    }

    #[test]
    fn bind_defaults_to_loopback() {
        assert_eq!(bind_ip("127.0.0.1"), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(bind_ip("localhost"), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert!(bind_ip("[::1]").is_loopback());
        assert!(bind_ip("0.0.0.0").is_unspecified());
        assert_eq!(bind_ip("192.168.1.5"), "192.168.1.5".parse::<IpAddr>().unwrap());
        assert!(bind_ip("mybox.lan").is_unspecified());
    }

    #[test]
    fn host_header_must_match_redirect_authority() {
        let allowed = allowed_hosts("127.0.0.1", 5000);
        let mut h = HeaderMap::new();
        assert!(!host_allowed(&h, &allowed), "missing Host");
        for ok in ["127.0.0.1:5000", "localhost:5000", "LOCALHOST:5000", "[::1]:5000"] {
            h.insert(HOST, ok.parse().unwrap());
            assert!(host_allowed(&h, &allowed), "{ok}");
        }
        for bad in ["evil.example:5000", "127.0.0.1:5001", "127.0.0.1"] {
            h.insert(HOST, bad.parse().unwrap());
            assert!(!host_allowed(&h, &allowed), "{bad}");
        }
        let lan = allowed_hosts("192.168.1.5", 4000);
        h.insert(HOST, "localhost:4000".parse().unwrap());
        assert!(!host_allowed(&h, &lan));
        h.insert(HOST, "192.168.1.5:4000".parse().unwrap());
        assert!(host_allowed(&h, &lan));
    }

    #[test]
    fn callback_payload_validation() {
        assert!(validate_callback(&cb(Some(MNEMONIC), Some("a.b.c"), Some("pem"))).is_ok());
        assert!(validate_callback(&cb(None, Some("a.b.c"), Some("pem"))).is_err());
        assert!(validate_callback(&cb(Some(MNEMONIC), Some(""), Some("pem"))).is_err());
        assert!(validate_callback(&cb(Some("fake words"), Some("t"), Some("p"))).is_err());
        let raw = SsoCallback {
            mnemonic: Some("not base64!".into()),
            new_token: Some("x".into()),
            private_key: Some("y".into()),
        };
        assert!(validate_callback(&raw).is_err());
    }

    /// Sends one raw HTTP/1.1 request and returns the response status code.
    async fn send(port: u16, method: &str, path: &str, host: &str) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf)[9..12].parse().unwrap()
    }

    /// A forged/invalid callback is refused and the login keeps waiting; the
    /// first well-formed one ends it.
    #[tokio::test]
    async fn invalid_callback_keeps_waiting() {
        let server = NativeCallbackServer::bind("127.0.0.1", None, Some(Duration::from_secs(30)))
            .await
            .unwrap();
        let port: u16 = server.redirect_uri.rsplit(':').next().unwrap()
            .trim_end_matches("/callback").parse().unwrap();
        let host = format!("127.0.0.1:{port}");
        let waiting = tokio::spawn(server.wait());
        let enc = |s: &str| {
            B64.encode(s).replace('+', "%2B").replace('/', "%2F").replace('=', "%3D")
        };
        let good = format!(
            "/callback?mnemonic={}&newToken={}&privateKey={}",
            enc(MNEMONIC),
            enc("a.b.c"),
            enc("pem")
        );

        assert_eq!(send(port, "GET", "/callback?mnemonic=x&newToken=y&privateKey=z", &host).await, 400);
        assert_eq!(send(port, "GET", &good, &format!("evil.example:{port}")).await, 400);
        assert_eq!(send(port, "POST", &good, &host).await, 405);
        assert_eq!(send(port, "GET", "/other", &host).await, 404);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished(), "still waiting after bad callbacks");

        assert_eq!(send(port, "GET", &good, &host).await, 303);
        let got = waiting.await.unwrap().expect("delivered");
        assert!(sso::callback_ok(&got));
    }

    #[tokio::test]
    async fn wait_times_out() {
        let server = NativeCallbackServer::bind("127.0.0.1", None, Some(Duration::from_millis(100)))
            .await
            .unwrap();
        let err = server.wait().await.err().expect("timed out");
        assert!(err.to_string().contains("Timed out"), "{err}");
    }
}
