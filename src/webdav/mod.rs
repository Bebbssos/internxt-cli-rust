//! WebDAV server mode. Serves an Internxt Drive (or active workspace) over
//! WebDAV so it can be mounted by any WebDAV client. Mirrors the observable
//! behaviour of upstream/cli's `webdav` server (handlers, status codes, XML shape),
//! but runs in the foreground as a normal command instead of as a pm2 service.
//!
//! Plain HTTP by default. HTTPS (self-signed or custom cert) is available when
//! built with the `webdav-tls` feature.

mod cache;
mod etag;
mod handlers;
mod precondition;
mod proppatch;
mod resource;
mod xml;

#[cfg(feature = "webdav-tls")]
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use base64::{engine::general_purpose::STANDARD as B64, Engine};

use internxt_core::config;
use internxt_core::models::Credentials;
use crate::serve::creds::SharedCreds;

/// Transport for the WebDAV listener.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Http,
    Https,
}

/// Runtime configuration for a `webdav` server run (built from CLI flags).
pub struct WebdavConfig {
    /// Bind + display host (e.g. `127.0.0.1`, `0.0.0.0`).
    pub host: String,
    pub port: u16,
    pub protocol: Protocol,
    /// Server request timeout in minutes (long transfers). 0 = no timeout.
    /// Reserved: accepted for parity/forward-compat, not yet wired to a timeout layer.
    #[allow(dead_code)]
    pub timeout_minutes: u64,
    /// Auto-create missing parent folders on PUT / MKCOL.
    pub create_full_path: bool,
    /// Optional HTTP Basic auth (username, password) required from clients.
    pub custom_auth: Option<(String, String)>,
    /// Delete files permanently instead of moving them to trash.
    pub delete_permanently: bool,
    /// Serve read-only: reject every mutating method (PUT / MKCOL / DELETE /
    /// MOVE / COPY / PROPPATCH) with 403.
    pub read_only: bool,
    /// Spool each PUT body to a temp file before uploading (instead of streaming
    /// the live client body straight to network storage). More robust under
    /// concurrent/slow clients; costs temp disk + a little latency.
    pub spool: bool,
    /// Directory for `--spool` temp files. `None` = system temp dir.
    pub spool_dir: Option<PathBuf>,
    /// TLS certificate (PEM). When omitted with `Https`, a self-signed cert is used.
    pub cert: Option<PathBuf>,
    /// TLS private key (PEM). Required alongside `cert`.
    pub key: Option<PathBuf>,
}

/// Shared server state. `creds` is behind a lock so a background task can swap
/// in a refreshed token without restarting the server; each request takes a
/// cheap snapshot (`ctx.creds()`) at its start.
pub struct Ctx {
    creds: Arc<SharedCreds>,
    pub config: WebdavConfig,
    pub root_folder: String,
    pub root_updated_at: String,
    /// Short-TTL cache of folder listings, to collapse the repeated tree walks
    /// that path resolution does under a burst of requests. Shared with the
    /// other serve backends running in the same process.
    pub cache: Arc<cache::FolderCache>,
    /// Limits concurrent PUT network transfers when set (`--max-concurrent-uploads`).
    /// `None` = unlimited. Shared (process-wide cap) across serve backends.
    pub upload_sem: Option<Arc<tokio::sync::Semaphore>>,
    /// Per-file upload size cap, enforced on PUT.
    pub upload_limit: crate::upload_limit::UploadLimit,
}

impl Ctx {
    /// Current credentials snapshot (a cheap `Arc` clone). Handlers hold this
    /// for the duration of one request so a mid-request refresh is consistent.
    pub fn creds(&self) -> Arc<Credentials> {
        self.creds.get()
    }

    /// Acquire an upload slot, blocking while the concurrency limit is saturated.
    /// Returns `None` when uploads are unlimited. The returned permit must be
    /// held for the duration of the network transfer.
    pub async fn acquire_upload(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        match &self.upload_sem {
            Some(sem) => Some(sem.acquire().await.expect("upload semaphore never closed")),
            None => None,
        }
    }
}

/// An error carrying an HTTP status; rendered as a WebDAV `<D:error>` document.
pub struct AppError {
    status: StatusCode,
    message: String,
    /// Extra response headers (`Retry-After`, `Content-Range` on a 416, ...).
    headers: Vec<(&'static str, String)>,
}

/// `Retry-After` sent with a 503 for a transient upstream failure (the official
/// CLI's `DEFAULT_RETRY_AFTER_SECONDS`).
const RETRY_AFTER_SECONDS: u32 = 5;

impl AppError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        AppError { status, message: message.into(), headers: Vec::new() }
    }
    pub fn with_header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, msg)
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, msg)
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }
    pub fn payload_too_large(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, msg)
    }
}

/// Map an internal error to the WebDAV response a client should see — upstream's
/// `errors.middleware.ts` plus `ErrorUtils.toWebDavStatus`.
///
/// Status:
///
/// * Internxt refused this client version -> 403 with an explanation.
/// * An upstream 408/425/429/5xx, or an upstream error without a body (proxy,
///   gateway) -> 503 + `Retry-After`: transient, so clients retry instead of
///   concluding the item is gone (a false 404 makes sync clients delete local
///   copies).
/// * An upstream 401/403 -> 502: our session's problem, not the WebDAV client's
///   credentials, so it must not look like a WebDAV auth failure (a 401 would
///   make clients re-prompt for a WebDAV password that cannot fix it).
/// * Any other upstream client-error status (404, 409, 402, ...) is passed
///   through; anything else, or no upstream status at all (network, IO) -> 500.
///
/// Message: when the server explained itself, its explanation is appended in
/// brackets the way upstream does (`"{message} [{detail}]"`, detail = the body's
/// `message`, an array joined with `", "` — core extracts it in
/// `ApiError::detail()`). With nothing quotable in the body the engine's full
/// message, raw body included, stands: it is all the diagnostic there is.
impl From<anyhow::Error> for AppError {
    fn from(e: anyhow::Error) -> Self {
        if crate::output::is_version_unsupported(&e) {
            return AppError::forbidden(crate::output::describe_fatal(&e).0);
        }
        let Some(api) = e.chain().find_map(|c| c.downcast_ref::<internxt_core::ApiError>()) else {
            return AppError::internal(format!("{e:#}"));
        };
        let message = match api.detail() {
            Some(detail) => format!("{} failed: HTTP {} [{detail}]", api.context(), api.status()),
            None => format!("{e:#}"),
        };
        let code = api.status_code();
        // A body that isn't the API's JSON (empty, or a proxy/CDN HTML page)
        // didn't come from the Drive API, so its status says nothing about the
        // item: treat it as transient rather than pass a 404 through.
        let api_body = serde_json::from_str::<serde_json::Value>(api.body())
            .map(|v| v.is_object())
            .unwrap_or(false);
        let transient = matches!(code, 408 | 425 | 429) || code >= 500 || !api_body;
        if transient {
            return AppError::new(StatusCode::SERVICE_UNAVAILABLE, message)
                .with_header("Retry-After", RETRY_AFTER_SECONDS.to_string());
        }
        if matches!(code, 401 | 403) {
            return AppError::new(StatusCode::BAD_GATEWAY, message);
        }
        match StatusCode::from_u16(code) {
            Ok(s) if s.is_client_error() => AppError::new(s, message),
            _ => AppError::internal(message),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        crate::serve::log::warn(&format!(
            "[ERROR] [{}] {}",
            self.status.as_u16(),
            self.message
        ));
        let body = xml::error(&self.message);
        let mut builder = Response::builder()
            .status(self.status)
            .header("Content-Type", "application/xml; charset=\"utf-8\"");
        for (name, value) in &self.headers {
            builder = builder.header(*name, value.as_str());
        }
        builder.body(Body::from(body)).unwrap()
    }
}

/// Per-request trace (`[METHOD] path`). Verbose-only: printed just when
/// `--verbose` is set, so a busy server doesn't spam stderr by default.
pub(crate) fn log(msg: &str) {
    crate::serve::log::trace(msg);
}

/// Whether the wire-level header dump is enabled: the shared `--verbose` flag.
fn debug_enabled() -> bool {
    crate::serve::log::verbose()
}

/// Run the WebDAV backend until `shutdown` resolves. Credentials, the folder
/// cache and the upload limiter are supplied by the `serve` orchestrator and
/// shared with any sibling backends.
pub async fn serve(
    shared: Arc<crate::serve::run::Shared>,
    config: WebdavConfig,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    // Validate custom-auth completeness up front.
    if let Some((u, p)) = &config.custom_auth {
        if u.trim().is_empty() || p.trim().is_empty() {
            return Err(anyhow!(
                "custom authentication requires both --username and --password"
            ));
        }
    }

    // Ensure the spool directory exists and is writable before we start serving.
    if let Some(dir) = &config.spool_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow!("spool directory {} is not usable: {e}", dir.display()))?;
    }

    let root_folder = shared.root_folder.clone();
    let root_updated_at = shared.root_updated_at.clone();

    let scheme = match config.protocol {
        Protocol::Http => "http",
        Protocol::Https => "https",
    };
    let banner = format!(
        "Internxt {} WebDAV server listening at {scheme}://{}:{}{}{}",
        config::client_version(),
        config.host,
        config.port,
        if config.custom_auth.is_some() {
            " (with custom authentication)"
        } else {
            ""
        },
        if config.read_only { " (read-only)" } else { "" },
    );
    let host = config.host.clone();
    let port = config.port;
    let protocol = config.protocol;
    let cert = config.cert.clone();
    let key = config.key.clone();

    let ctx = Arc::new(Ctx {
        creds: shared.creds.clone(),
        config,
        root_folder,
        root_updated_at,
        cache: shared.cache.clone(),
        upload_sem: shared.upload_sem.clone(),
        upload_limit: shared.upload_limit,
    });

    let app = Router::new().fallback(dispatch).with_state(ctx);

    crate::output::status(&banner);

    match protocol {
        Protocol::Http => {
            let listener = tokio::net::TcpListener::bind((host.as_str(), port))
                .await
                .map_err(|e| anyhow!("failed to bind {host}:{port}: {e}"))?;
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await?;
        }
        Protocol::Https => {
            tokio::select! {
                res = serve_https(&host, port, cert, key, app) => res?,
                _ = shutdown => {}
            }
        }
    }
    Ok(())
}

pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Root request dispatcher: authenticates then routes by HTTP method (including
/// the WebDAV verbs axum's normal routing can't match).
async fn dispatch(State(ctx): State<Arc<Ctx>>, req: Request) -> Response {
    let host = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| req.uri().authority().map(|a| a.as_str()));
    if !host_allowed(&ctx.config.host, host) {
        let resp = AppError::new(
            StatusCode::MISDIRECTED_REQUEST,
            "Unexpected Host header for a server bound to loopback.",
        )
        .into_response();
        return resp;
    }
    if let Some(resp) = check_auth(&ctx, &req) {
        return resp;
    }

    let method = req.method().clone();
    log(&format!("[{}] {}", method.as_str(), req.uri().path()));

    // Opt-in wire-level debug: dump the request line + all headers so we can see
    // exactly what a client (e.g. WinSCP) sends. Enable with --verbose.
    if debug_enabled() {
        eprintln!("  >> {} {} {:?}", method.as_str(), req.uri(), req.version());
        for (name, value) in req.headers() {
            eprintln!("  >> {}: {}", name, value.to_str().unwrap_or("<binary>"));
        }
    }

    // Read-only mode: reject every mutating verb up front (draining the body so
    // keep-alive survives), before any handler touches the Drive.
    if ctx.config.read_only
        && matches!(
            method.as_str(),
            "PUT" | "MKCOL" | "DELETE" | "MOVE" | "COPY" | "PROPPATCH"
        )
    {
        let resp = handlers::unsupported(
            req,
            StatusCode::FORBIDDEN,
            "Server is running in read-only mode.",
        )
        .await
        .unwrap_or_else(|e| e.into_response());
        return resp;
    }

    let result = match method.as_str() {
        "OPTIONS" => handlers::options(req),
        "PROPFIND" => handlers::propfind(&ctx, req).await,
        "GET" => handlers::get(&ctx, req, false).await,
        "HEAD" => handlers::get(&ctx, req, true).await,
        "PUT" => handlers::put(&ctx, req).await,
        "MKCOL" => handlers::mkcol(&ctx, req).await,
        "DELETE" => handlers::delete(&ctx, req).await,
        "MOVE" => handlers::mv(&ctx, req).await,
        "LOCK" => handlers::lock(&ctx, req).await,
        "UNLOCK" => {
            // No body expected, but drain defensively to preserve keep-alive.
            handlers::drain_body(req.into_body()).await;
            Ok(status_response(StatusCode::NO_CONTENT))
        }
        "COPY" => {
            handlers::unsupported(req, StatusCode::NOT_IMPLEMENTED, "COPY is not implemented yet.")
                .await
        }
        "PROPPATCH" => handlers::proppatch(&ctx, req).await,
        other => {
            let msg = format!("Method {other} not allowed");
            handlers::unsupported(req, StatusCode::METHOD_NOT_ALLOWED, msg).await
        }
    };

    let resp = result.unwrap_or_else(|e| e.into_response());
    if debug_enabled() {
        eprintln!("  << {} response {}", method.as_str(), resp.status().as_u16());
        for (name, value) in resp.headers() {
            eprintln!("  << {}: {}", name, value.to_str().unwrap_or("<binary>"));
        }
    }
    resp
}

/// DNS-rebinding guard. A server bound to loopback is reachable by any web
/// page in the user's browser once the page's own hostname is re-resolved to
/// 127.0.0.1 — and with no auth configured it would read and change the
/// Drive. The browser still sends the page's hostname as `Host`, so on a
/// loopback bind only loopback spellings (and the bind host itself) are
/// accepted; the port isn't compared (a local reverse proxy may forward its
/// own). Binding a non-loopback address is an explicit opt-in to network
/// access under any name, so no check applies there. A request without a
/// `Host` (HTTP/1.0) isn't from a browser and passes.
fn host_allowed(bind_host: &str, host: Option<&str>) -> bool {
    let bind = bind_host.trim_start_matches('[').trim_end_matches(']');
    let bind_is_loopback = bind.eq_ignore_ascii_case("localhost")
        || bind.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let Some(host) = host else { return true };
    if !bind_is_loopback {
        return true;
    }
    // Strip the port: `[v6]:port` or `name:port`.
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    let name = name.trim_end_matches('.');
    name.eq_ignore_ascii_case("localhost")
        || name.eq_ignore_ascii_case(bind)
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Enforce optional HTTP Basic auth. Returns `Some(401)` when the request is
/// rejected, `None` when it may proceed.
fn check_auth(ctx: &Ctx, req: &Request) -> Option<Response> {
    let (want_user, want_pass) = ctx.config.custom_auth.as_ref()?;

    let unauthorized = |msg: &str| -> Option<Response> {
        let mut resp = AppError::new(StatusCode::UNAUTHORIZED, msg).into_response();
        resp.headers_mut().insert(
            "WWW-Authenticate",
            HeaderValue::from_static("Basic realm=\"Internxt WebDAV\""),
        );
        Some(resp)
    };

    let header = match req.headers().get("authorization").and_then(|v| v.to_str().ok()) {
        Some(h) => h,
        None => return unauthorized("Missing Authorization header."),
    };
    let b64 = match header.strip_prefix("Basic ") {
        Some(b) => b,
        None => return unauthorized("Only Basic authentication is supported."),
    };
    let decoded = match B64.decode(b64).ok().and_then(|b| String::from_utf8(b).ok()) {
        Some(d) => d,
        None => return unauthorized("Invalid authentication credentials format."),
    };
    let (user, pass) = match decoded.split_once(':') {
        Some(pair) => pair,
        None => return unauthorized("Invalid authentication credentials format."),
    };
    if user == want_user && pass == want_pass {
        None
    } else {
        unauthorized("Authentication failed. Check your WebDAV custom credentials.")
    }
}

/// An empty-body response with just a status code.
pub(crate) fn status_response(status: StatusCode) -> Response {
    Response::builder().status(status).body(Body::empty()).unwrap()
}

// ---- HTTPS ----

#[cfg(feature = "webdav-tls")]
async fn serve_https(
    host: &str,
    port: u16,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    app: Router,
) -> Result<()> {
    use axum_server::tls_rustls::RustlsConfig;

    let tls = match (cert, key) {
        (Some(cert), Some(key)) => RustlsConfig::from_pem_file(cert, key)
            .await
            .map_err(|e| anyhow!("failed to load TLS cert/key: {e}"))?,
        (None, None) => {
            crate::output::status("No --cert/--key given; generating a self-signed certificate.");
            let (cert_pem, key_pem) = self_signed_cert(host)?;
            RustlsConfig::from_pem(cert_pem.into_bytes(), key_pem.into_bytes())
                .await
                .map_err(|e| anyhow!("failed to build self-signed TLS config: {e}"))?
        }
        _ => {
            return Err(anyhow!("--cert and --key must be provided together"));
        }
    };

    let addr: SocketAddr = resolve_addr(host, port)?;
    axum_server::bind_rustls(addr, tls)
        .serve(app.into_make_service())
        .await?;
    Ok(())
}

#[cfg(not(feature = "webdav-tls"))]
async fn serve_https(
    _host: &str,
    _port: u16,
    _cert: Option<PathBuf>,
    _key: Option<PathBuf>,
    _app: Router,
) -> Result<()> {
    Err(anyhow!(
        "HTTPS is not available: this binary was built without the `webdav-tls` feature"
    ))
}

#[cfg(feature = "webdav-tls")]
fn self_signed_cert(host: &str) -> Result<(String, String)> {
    let mut sans = vec!["localhost".to_string()];
    if !host.is_empty() && host != "0.0.0.0" && !sans.contains(&host.to_string()) {
        sans.push(host.to_string());
    }
    let cert = rcgen::generate_simple_self_signed(sans)
        .map_err(|e| anyhow!("failed to generate self-signed cert: {e}"))?;
    Ok((cert.cert.pem(), cert.signing_key.serialize_pem()))
}

#[cfg(feature = "webdav-tls")]
fn resolve_addr(host: &str, port: u16) -> Result<SocketAddr> {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .map_err(|e| anyhow!("failed to resolve {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| anyhow!("no address resolved for {host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use internxt_core::ApiError;

    fn api_err(code: u16, body: &str) -> anyhow::Error {
        anyhow::Error::new(ApiError::new("getFolderMeta", StatusCode::from_u16(code).unwrap(), body))
            .context("while resolving")
    }

    fn mapped(e: anyhow::Error) -> (u16, Option<String>) {
        let a = AppError::from(e);
        let retry = a.headers.iter().find(|(n, _)| *n == "Retry-After").map(|(_, v)| v.clone());
        (a.status.as_u16(), retry)
    }

    #[test]
    fn host_check_blocks_rebinding_on_loopback_only() {
        for ok in ["127.0.0.1:3005", "localhost:3005", "LOCALHOST", "[::1]:3005", "127.0.0.1", "localhost.:1"] {
            assert!(host_allowed("127.0.0.1", Some(ok)), "{ok}");
        }
        for bad in ["evil.example", "evil.example:3005", "127.0.0.1.evil.example", "[::2]:3005", ""] {
            assert!(!host_allowed("127.0.0.1", Some(bad)), "{bad}");
        }
        assert!(host_allowed("localhost", Some("localhost:9")));
        assert!(!host_allowed("::1", Some("evil.example")));
        assert!(host_allowed("::1", Some("[::1]:9")));
        // No Host at all (HTTP/1.0): not a browser.
        assert!(host_allowed("127.0.0.1", None));
        // A network bind opted into any name.
        assert!(host_allowed("0.0.0.0", Some("evil.example")));
        assert!(host_allowed("192.168.1.5", Some("nas.lan:3005")));
    }

    #[test]
    fn upstream_errors_map_like_official_cli() {
        assert_eq!(mapped(api_err(500, r#"{"message":"boom"}"#)), (503, Some("5".into())));
        assert_eq!(mapped(api_err(429, r#"{"message":"slow down"}"#)), (503, Some("5".into())));
        assert_eq!(mapped(api_err(404, "")), (503, Some("5".into())));
        assert_eq!(mapped(api_err(404, "<html>Not Found</html>")), (503, Some("5".into())));
        assert_eq!(mapped(api_err(401, r#"{"message":"jwt"}"#)), (502, None));
        assert_eq!(mapped(api_err(403, r#"{"message":"no"}"#)), (502, None));
        assert_eq!(mapped(api_err(409, r#"{"message":"exists"}"#)), (409, None));
        assert_eq!(mapped(api_err(404, r#"{"message":"gone"}"#)), (404, None));
        assert_eq!(mapped(api_err(402, "{}")), (402, None));
        assert_eq!(mapped(anyhow::anyhow!("connection reset")), (500, None));
    }

    #[test]
    fn a_non_error_status_falls_back_to_500() {
        // Nothing should produce these, but a 2xx/3xx answer rendered as a
        // failure would be a nonsense response — 500 is the honest one.
        assert_eq!(mapped(api_err(200, "{}")), (500, None));
        assert_eq!(mapped(api_err(302, "{}")), (500, None));
    }

    #[test]
    fn an_untyped_error_is_still_a_500() {
        let e = AppError::from(anyhow!("connection reset by peer"));
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(e.message, "connection reset by peer");
        // Text that merely looks like an API error is not one.
        let looks_like = AppError::from(anyhow!("getFolderMeta failed: HTTP 404 Not Found: {{}}"));
        assert_eq!(looks_like.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn the_server_detail_is_appended_in_brackets() {
        // upstream: `message += " [" + detail + "]"`, detail = the body's `message`.
        let e = AppError::from(api_err(404, r#"{"statusCode":404,"message":"Folder not found"}"#));
        assert_eq!(e.message, "getFolderMeta failed: HTTP 404 Not Found [Folder not found]");
        // An array `message` (NestJS validation) is joined by core.
        let e = AppError::from(api_err(400, r#"{"message":["name must be a string","name is required"]}"#));
        assert_eq!(
            e.message,
            "getFolderMeta failed: HTTP 400 Bad Request [name must be a string, name is required]"
        );
    }

    #[test]
    fn without_a_detail_the_raw_message_is_kept() {
        // No `message` field, non-JSON, and empty bodies all leave nothing to
        // quote — the engine's full message (raw body included) stands.
        let e = AppError::from(api_err(500, r#"{"statusCode":500,"error":"Internal Server Error"}"#));
        assert_eq!(
            e.message,
            r#"while resolving: getFolderMeta failed: HTTP 500 Internal Server Error: {"statusCode":500,"error":"Internal Server Error"}"#
        );
        let e = AppError::from(api_err(404, ""));
        assert_eq!(e.message, "while resolving: getFolderMeta failed: HTTP 404 Not Found");
    }

    #[test]
    fn the_mapped_status_is_what_the_response_carries() {
        let resp = AppError::from(api_err(409, r#"{"message":"exists"}"#)).into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn version_refusal_is_403_with_explanation() {
        let e = api_err(
            403,
            r#"{"message":"Update required","errorCode":"CLIENT_VERSION_UNSUPPORTED"}"#,
        );
        let a = AppError::from(e);
        assert_eq!(a.status.as_u16(), 403);
        assert!(a.message.contains("no longer accepts this client version"), "{}", a.message);
    }
}
