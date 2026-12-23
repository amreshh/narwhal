//! Narwhal server: a small file API over a root directory, plus the static
//! WASM frontend.

mod confined;
mod error;
mod fsops;
mod jobs;
mod trash;

use axum::{
    body::Body,
    extract::{FromRequestParts, Path as UrlPath, Query, Request, State},
    http::{header, request::Parts, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post, put},
    Json, Router,
};
use confined::{Dir, Root};
use error::{ApiError, ApiResult};
use jobs::{Jobs, Task};
use narwhal_shared::{
    shown, vjoin, vname, CreateReq, DeleteReq, Info, Job, Listing, OpReport, Place, RenameReq, SearchReport,
    SizeReport, TransferOp, TransferReq, TrashItem, TrashReq,
};
use serde::Deserialize;
use std::{
    ffi::OsString,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::io::AsyncWriteExt;
use tower::ServiceExt;
use tower_http::{
    compression::Compression,
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};

struct Config {
    root: Root,
    root_name: String,
    read_only: bool,
    /// Deleting moves items to the Trash.
    trash: bool,
    /// Trash items older than this are deleted for good; 0 = never.
    trash_days: u64,
    places: Vec<Place>,
    /// Default number of files the app uploads at once.
    upload_parallel: u32,
    /// Largest upload in bytes; 0 = unlimited.
    max_upload: u64,
    /// Host names the server answers to; empty = any.
    allowed_hosts: Vec<String>,
    /// The header in which the login proxy names the user, for the log.
    user_header: Option<HeaderName>,
    /// Copies, moves and deletions that run, or ended lately.
    jobs: Jobs,
    /// Content-Security-Policy for the app's pages.
    app_csp: HeaderValue,
    /// The release version and git commit, from the image (see the Dockerfile).
    version: Option<String>,
    commit: Option<String>,
}

type AppState = Arc<Config>;

// The image's static (musl) build. musl's own allocator takes one lock for
// every allocation, which made parallel requests several times slower than
// with glibc's (e.g. listing big folders).
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Stop at startup because of bad configuration.
fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("{msg}");
    std::process::exit(1);
}

/// A setting, trimmed; empty counts as unset.
fn env(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) => Some(v.trim().to_string()).filter(|v| !v.is_empty()),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => fail(format!("{key} is not valid UTF-8")),
    }
}

/// A yes/no setting. Anything else stops the server instead of silently
/// meaning "no" (`NARWHAL_READ_ONLY=ture` must not leave the storage writable).
fn env_bool(key: &str, default: bool) -> bool {
    match env(key).map(|v| v.to_ascii_lowercase()).as_deref() {
        None => default,
        Some("1" | "true" | "yes" | "on") => true,
        Some("0" | "false" | "no" | "off") => false,
        Some(v) => fail(format!("{key}={v:?} is not a yes/no value; use true or false")),
    }
}

/// A number setting. An invalid one stops the server instead of silently
/// falling back to the default (`NARWHAL_MAX_UPLOAD_MB=10GB` is not "unlimited").
fn env_num<T: std::str::FromStr>(key: &str, default: T) -> T {
    match env(key) {
        None => default,
        Some(v) => v.parse().unwrap_or_else(|_| fail(format!("{key}={v:?} is not a valid number"))),
    }
}

/// `NARWHAL_PLACES="Documents=/docs,Media=/media"`
fn parse_places(raw: &str) -> Vec<Place> {
    raw.split(',')
        .filter_map(|item| {
            let (name, path) = item.split_once('=')?;
            let (name, path) = (name.trim(), path.trim());
            (!name.is_empty() && path.starts_with('/'))
                .then(|| Place { name: name.to_string(), path: path.to_string() })
        })
        .collect()
}

/// Allow as many open files as the system lets this process have: every
/// connection uses one, and so does each folder level of a copy or delete.
fn raise_open_file_limit() {
    use rustix::process::{getrlimit, setrlimit, Resource, Rlimit};
    if let Rlimit { current: Some(current), maximum: Some(max) } = getrlimit(Resource::Nofile) {
        if current < max {
            let _ = setrlimit(Resource::Nofile, Rlimit { current: Some(max), maximum: Some(max) });
        }
    }
}

fn main() {
    // `narwhal healthcheck` is the image's HEALTHCHECK. The image has no
    // shell or curl, so the binary itself asks the running server.
    if std::env::args_os().nth(1).is_some_and(|a| a == "healthcheck") {
        let addr = health_addr(bind_addr());
        if let Err(e) = healthcheck(addr) {
            fail(format!("health check of {addr} failed: {e}"));
        }
        return;
    }
    serve();
}

/// `NARWHAL_BIND`: the address to listen on.
fn bind_addr() -> SocketAddr {
    env("NARWHAL_BIND")
        .unwrap_or_else(|| "[::]:8080".into())
        .parse()
        .unwrap_or_else(|_| fail("NARWHAL_BIND must be host:port, e.g. [::]:8080 or 0.0.0.0:8080"))
}

#[tokio::main]
async fn serve() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=info".into()),
        )
        .init();
    raise_open_file_limit();

    let root_raw = env("NARWHAL_ROOT").unwrap_or_else(|| "/data".into());
    let root = Root::open(Path::new(&root_raw), trash::DIR)
        .unwrap_or_else(|e| fail(format!("NARWHAL_ROOT {root_raw:?} is not usable: {e}")));
    let static_dir = PathBuf::from(env("NARWHAL_STATIC_DIR").unwrap_or_else(|| "./static".into()));
    let bind = bind_addr();

    let cfg = Arc::new(Config {
        root,
        root_name: env("NARWHAL_ROOT_NAME").unwrap_or_else(|| "Storage".into()),
        read_only: env_bool("NARWHAL_READ_ONLY", false),
        trash: env_bool("NARWHAL_TRASH", true),
        trash_days: env_num("NARWHAL_TRASH_DAYS", 30),
        places: env("NARWHAL_PLACES").map(|p| parse_places(&p)).unwrap_or_default(),
        max_upload: env_num("NARWHAL_MAX_UPLOAD_MB", 0u64).saturating_mul(1024 * 1024),
        upload_parallel: env_num("NARWHAL_UPLOAD_PARALLEL", 3u32).clamp(1, 16),
        allowed_hosts: env("NARWHAL_ALLOWED_HOSTS")
            .map(|v| {
                v.split(',')
                    .map(|h| host_without_port(h.trim()).to_ascii_lowercase())
                    .filter(|h| !h.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        user_header: env("NARWHAL_USER_HEADER").map(|h| {
            h.parse().unwrap_or_else(|_| fail(format!("NARWHAL_USER_HEADER={h:?} is not a valid header name")))
        }),
        jobs: Jobs::new(),
        app_csp: app_csp(&static_dir),
        version: env("NARWHAL_VERSION"),
        commit: env("NARWHAL_COMMIT"),
    });

    let listener = listen(bind).unwrap_or_else(|e| fail(format!("cannot listen on {bind}: {e}")));
    let local = listener.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| bind.to_string());
    let stack = if local.starts_with('[') { "IPv4 + IPv6" } else { "IPv4 only" };

    tracing::info!(
        version = cfg.version.as_deref().unwrap_or("none"),
        commit = cfg.commit.as_deref().unwrap_or("unknown"),
        root = %cfg.root.path().display(),
        static_dir = %static_dir.display(),
        read_only = cfg.read_only,
        trash = cfg.trash,
        trash_days = cfg.trash_days,
        "starting narwhal on {local} ({stack})"
    );
    if cfg.allowed_hosts.is_empty() {
        tracing::warn!(
            "NARWHAL_ALLOWED_HOSTS is not set: a malicious website can point its own domain at this server and use it \
             through a visitor's browser (DNS rebinding). Set it to the host names you use, e.g. localhost,127.0.0.1"
        );
    }
    if static_dir.canonicalize().is_ok_and(|s| s.starts_with(cfg.root.path())) && !cfg.read_only {
        tracing::warn!("NARWHAL_STATIC_DIR is inside NARWHAL_ROOT: anyone using the app can change the app itself");
    }

    if cfg.trash && !cfg.read_only && cfg.trash_days > 0 {
        let c = cfg.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                tick.tick().await;
                let c = c.clone();
                if let Ok(rep) = blocking(move || Ok(trash::expire(&c.root, c.trash_days))).await {
                    if rep.done > 0 || !rep.errors.is_empty() {
                        tracing::info!(removed = rep.done, errors = ?rep.errors, "emptied old Trash items");
                    }
                }
            }
        });
    }

    let server = axum::serve(listener, app(cfg.clone(), &static_dir));
    let shutdown = async move {
        shutdown_signal().await;
        // The process ends once they have, cleaned up behind them.
        cfg.jobs.close();
    };
    server.with_graceful_shutdown(shutdown).await.expect("server error");
}

/// The whole server: the API, and the app in `static_dir`.
fn app(cfg: AppState, static_dir: &Path) -> Router {
    let api = Router::new()
        .route("/api/info", get(info))
        .route("/api/list", get(list))
        .route("/api/download", get(download))
        .route("/api/search", get(search))
        .route("/api/size", get(size))
        .route("/api/mkdir", post(mkdir))
        .route("/api/touch", post(touch))
        .route("/api/rename", post(rename))
        .route("/api/delete", post(delete))
        .route("/api/transfer", post(transfer))
        .route("/api/trash", get(trash_list).post(trash_move))
        .route("/api/trash/restore", post(trash_restore))
        .route("/api/trash/purge", post(trash_purge))
        .route("/api/trash/empty", post(trash_empty))
        .route("/api/upload", put(upload))
        .route("/api/upload/check", get(upload_check))
        .route("/api/jobs/{id}", get(job))
        .route("/api/jobs/{id}/cancel", post(job_cancel))
        .route("/api/{*rest}", any(|| async { ApiError::not_found("Unknown API endpoint") }))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(cfg.clone());

    // The SPA: hashed assets from trunk, index.html as fallback.
    let spa = Compression::new(ServeDir::new(static_dir).fallback(ServeFile::new(static_dir.join("index.html"))));

    api.fallback_service(spa).layer(middleware::from_fn_with_state(cfg, guard)).layer(TraceLayer::new_for_http())
}

/// Open the listening socket.
///
/// `[::]:PORT` (the default) means "every address": a dual-stack socket that
/// accepts both IPv4 and IPv6, so `localhost` works whichever family it
/// resolves to. Rootless Podman, for example, forwards a connection to the
/// container over the same family it arrived on, and an IPv4-only server then
/// shows up as "connection reset". If the host or pod has IPv6 disabled, it
/// falls back to IPv4 on the same port. Any other address is bound exactly.
fn listen(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};

    fn open(addr: SocketAddr, dual_stack: bool) -> std::io::Result<std::net::TcpListener> {
        let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        if dual_stack {
            socket.set_only_v6(false)?;
        }
        socket.set_reuse_address(true)?;
        socket.bind(&SockAddr::from(addr))?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    }

    let std_listener = match addr {
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => open(addr, true).or_else(|e| {
            let v4 = SocketAddr::from(([0, 0, 0, 0], addr.port()));
            eprintln!("IPv6 is unavailable ({e}); listening on {v4} instead");
            open(v4, false)
        })?,
        _ => open(addr, false)?,
    };
    tokio::net::TcpListener::from_std(std_listener)
}

/// Where `narwhal healthcheck` finds the server: on loopback when it listens
/// on every address (`[::]` accepts IPv4 too, or fell back to it).
fn health_addr(bind: SocketAddr) -> SocketAddr {
    if bind.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], bind.port()))
    } else {
        bind
    }
}

/// Asks the server at `addr` for `/healthz`: healthy when it answers 200.
fn healthcheck(addr: SocketAddr) -> std::io::Result<()> {
    use std::io::{Read, Write};
    let timeout = std::time::Duration::from_secs(3);
    let mut conn = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    conn.set_read_timeout(Some(timeout))?;
    conn.set_write_timeout(Some(timeout))?;
    conn.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
    // The start of the status line, "HTTP/1.1 200 OK".
    let mut status = [0; 12];
    conn.read_exact(&mut status)?;
    if status.starts_with(b"HTTP/1.") && status.ends_with(b" 200") {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("it answered {:?}", String::from_utf8_lossy(&status))))
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutting down");
}

// ---------------------------------------------------------------------------
// Request guard and security headers
// ---------------------------------------------------------------------------

/// `example.com:8080` -> `example.com`, `[::1]:8080` -> `[::1]`.
fn host_without_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.find(']').map_or(host, |i| &host[..=i]);
    }
    match host.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => host,
    }
}

/// Decide whether a request may proceed.
///
/// - With `allowed_hosts` set, other host names are refused. This stops DNS
///   rebinding, where a malicious site points its own domain at this server.
/// - Writes (anything but GET/HEAD/OPTIONS) must come from this app's own
///   origin. This stops cross-site request forgery, e.g. a page elsewhere
///   submitting a form to this server with the user's cookies.
fn check_request(
    method: &Method,
    host: Option<&str>,
    headers: &HeaderMap,
    allowed_hosts: &[String],
) -> Result<(), &'static str> {
    if !allowed_hosts.is_empty() {
        let name = host.map(|h| host_without_port(h).to_ascii_lowercase()).unwrap_or_default();
        if !allowed_hosts.contains(&name) {
            return Err("Unknown host name");
        }
    }
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    let header = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    // Modern browsers say where a request comes from.
    match header(header::HeaderName::from_static("sec-fetch-site")) {
        Some("same-origin" | "none") => return Ok(()),
        Some(_) => return Err("Cross-site requests are not allowed"),
        None => {}
    }
    // Older browsers: the Origin, if sent, must match the Host. Non-browser
    // clients (curl, scripts) send neither header and are let through.
    if let Some(origin) = header(header::ORIGIN) {
        let origin_host = origin.split_once("://").map(|(_, rest)| rest);
        let same = matches!((origin_host, host), (Some(o), Some(h)) if o.eq_ignore_ascii_case(h));
        if !same {
            return Err("Cross-site requests are not allowed");
        }
    }
    Ok(())
}

/// Standard base64 (padded), for the hashes in a Content-Security-Policy.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], chunk.get(1).copied().unwrap_or(0), chunk.get(2).copied().unwrap_or(0)];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            out.push(if i <= chunk.len() { ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// `'sha256-…'` sources for the inline scripts of a page (Trunk's loader),
/// so the policy can allow exactly those and no others.
fn inline_script_hashes(html: &str) -> Vec<String> {
    use sha2::{Digest, Sha256};
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<script") {
        rest = &rest[start..];
        let (Some(tag_end), Some(close)) = (rest.find('>'), rest.find("</script>")) else { break };
        if tag_end < close && !rest[..tag_end].contains("src=") {
            // Browsers hash the text with line breaks normalized to \n.
            let body = rest[tag_end + 1..close].replace("\r\n", "\n").replace('\r', "\n");
            out.push(format!("'sha256-{}'", base64(&Sha256::digest(body.as_bytes()))));
        }
        rest = &rest[close + "</script>".len()..];
    }
    out
}

/// The app's Content-Security-Policy: only its own scripts (and its loader)
/// run, and it talks to nothing but this server. Inline styles are allowed,
/// as the UI sets `style` attributes.
fn app_csp(static_dir: &Path) -> HeaderValue {
    let index = static_dir.join("index.html");
    let hashes = match std::fs::read_to_string(&index) {
        Ok(html) => inline_script_hashes(&html).join(" "),
        Err(e) => {
            tracing::warn!("cannot read {}: {e}", index.display());
            String::new()
        }
    };
    let csp = format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval' {hashes}; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    HeaderValue::from_str(&csp).unwrap_or_else(|_| HeaderValue::from_static("frame-ancestors 'none'"))
}

async fn guard(State(cfg): State<AppState>, req: Request, next: Next) -> Response {
    // Kubelet probes use the pod IP as host name.
    if req.uri().path() != "/healthz" {
        // HTTP/2 carries the host in the URI authority instead of a Host header.
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| req.uri().authority().map(|a| a.as_str()));
        if let Err(msg) = check_request(req.method(), host, req.headers(), &cfg.allowed_hosts) {
            tracing::warn!(method = %req.method(), uri = %req.uri(), host = ?host, "refused: {msg}");
            return ApiError::forbidden(msg).into_response();
        }
    }
    let is_api = req.uri().path().starts_with("/api/");
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    // The app must not be framed by other sites (clickjacking).
    headers.entry(header::X_FRAME_OPTIONS).or_insert(HeaderValue::from_static("DENY"));
    headers.entry(header::X_CONTENT_TYPE_OPTIONS).or_insert(HeaderValue::from_static("nosniff"));
    // Folder and file names are in the API's URLs: never send them elsewhere.
    headers.entry(header::REFERRER_POLICY).or_insert(HeaderValue::from_static("no-referrer"));
    // Browsers may keep things, but have to ask whether they're still
    // current. Without this they guess: a replaced file's old content, or an
    // old index.html after an upgrade, could show for weeks.
    let cache = if is_api { "private, no-cache" } else { "no-cache" };
    headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static(cache));
    if !is_api {
        headers.entry(header::CONTENT_SECURITY_POLICY).or_insert(cfg.app_csp.clone());
    }
    res
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn root_path() -> String {
    "/".into()
}

#[derive(Deserialize)]
struct PathQuery {
    #[serde(default = "root_path")]
    path: String,
}

#[derive(Deserialize)]
struct DownloadQuery {
    path: String,
    #[serde(default)]
    inline: bool,
}

#[derive(Deserialize)]
struct UploadQuery {
    /// Folder to upload into.
    #[serde(default = "root_path")]
    path: String,
    /// The file's path below that folder (`a.jpg` or `photos/2024/a.jpg`).
    rel: String,
    /// Exact size in bytes.
    size: u64,
    /// Hex SHA-256 of the content.
    sha256: String,
    /// A repeat of an attempt that may have arrived: reuse an identical file.
    #[serde(default)]
    retry: bool,
}

#[derive(Deserialize)]
struct UploadCheckQuery {
    /// As for the upload itself.
    #[serde(default = "root_path")]
    path: String,
    rel: String,
    size: u64,
    /// Given when an earlier attempt may have arrived.
    sha256: Option<String>,
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default = "root_path")]
    path: String,
    q: String,
    limit: Option<usize>,
}

async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> ApiResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f).await?
}

/// `blocking` for walks through many folders. `f` gets a flag that is set
/// when the client goes away (this future is dropped), so that a walk nobody
/// waits for any more ends.
async fn walk<T, F>(f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce(&AtomicBool) -> ApiResult<T> + Send + 'static,
{
    struct SetOnDrop(Arc<AtomicBool>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let _guard = SetOnDrop(stop.clone());
    blocking(move || f(&stop)).await
}

/// Who sent a request, as the login proxy in front of the server says.
struct User(Option<String>);

impl FromRequestParts<AppState> for User {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, cfg: &AppState) -> Result<Self, Self::Rejection> {
        let value = cfg.user_header.as_ref().and_then(|h| parts.headers.get(h));
        Ok(User(value.map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())))
    }
}

/// A line in the log about a change someone made. Write it where the change is
/// made, on the blocking pool: a handler just ends when its client goes away,
/// which the change doesn't. Text is written quoted and
/// escaped, so a file name can't fake a line.
macro_rules! activity {
    ($user:expr, $action:expr, $($fields:tt)*) => {
        tracing::info!(target: "activity", user = $user.0.as_deref(), action = $action, $($fields)*)
    };
}

/// How long the request that starts a job waits for its end: most take no
/// longer, and then their outcome is in the first answer.
const JOB_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Do `work` on `items` (to `dest`) as a job, with a line in the log when it
/// starts and one when it ends.
async fn run_job(
    cfg: &AppState,
    user: User,
    action: &'static str,
    items: Vec<String>,
    dest: Option<String>,
    work: impl FnOnce(&Root, &[String], &Task) -> OpReport + Send + 'static,
) -> Json<Job> {
    let c = cfg.clone();
    let job = cfg.jobs.start(items.len(), move |id, task| {
        activity!(user, action, job = id, ?items, dest, "started");
        let r = work(&c.root, &items, task);
        activity!(user, action, job = id, done = r.done, cancelled = r.cancelled, ids = ?r.ids, errors = ?r.errors, "ended");
        r
    });
    job.wait(JOB_WAIT).await;
    Json(job.status())
}

fn find_job(cfg: &Config, id: &str) -> ApiResult<Arc<jobs::Job>> {
    cfg.jobs.get(id).ok_or_else(|| ApiError::not_found("No such operation. The server may have restarted meanwhile"))
}

async fn job(State(cfg): State<AppState>, UrlPath(id): UrlPath<String>) -> ApiResult<Json<Job>> {
    Ok(Json(find_job(&cfg, &id)?.status()))
}

async fn job_cancel(State(cfg): State<AppState>, user: User, UrlPath(id): UrlPath<String>) -> ApiResult<Json<Job>> {
    let job = find_job(&cfg, &id)?;
    activity!(user, "cancel", job = id, "requested");
    job.cancel();
    job.wait(JOB_WAIT).await;
    Ok(Json(job.status()))
}

fn ensure_writable(cfg: &Config) -> ApiResult<()> {
    if cfg.read_only {
        Err(ApiError::forbidden("This storage is read-only"))
    } else {
        Ok(())
    }
}

async fn info(State(cfg): State<AppState>) -> ApiResult<Json<Info>> {
    blocking(move || {
        Ok(Info {
            name: cfg.root_name.clone(),
            read_only: cfg.read_only,
            disk: fsops::disk_info(cfg.root.dir()),
            places: fsops::places(&cfg.root, &cfg.root_name, &cfg.places),
            trash: trash_enabled(&cfg),
            trash_items: if trash_enabled(&cfg) { trash::count(&cfg.root) } else { 0 },
            upload_parallel: cfg.upload_parallel,
            max_upload: cfg.max_upload,
            version: cfg.version.clone(),
            commit: cfg.commit.clone(),
        })
    })
    .await
    .map(Json)
}

async fn list(State(cfg): State<AppState>, Query(q): Query<PathQuery>) -> ApiResult<Json<Listing>> {
    blocking(move || fsops::list_dir(&cfg.root, &q.path, !cfg.read_only)).await.map(Json)
}

async fn search(State(cfg): State<AppState>, Query(q): Query<SearchQuery>) -> ApiResult<Json<SearchReport>> {
    let limit = q.limit.unwrap_or(500).clamp(1, 5000);
    walk(move |stop| fsops::search(&cfg.root, &q.path, &q.q, limit, stop)).await.map(Json)
}

async fn size(State(cfg): State<AppState>, Query(q): Query<PathQuery>) -> ApiResult<Json<SizeReport>> {
    walk(move |stop| fsops::size_of(&cfg.root, &q.path, stop)).await.map(Json)
}

async fn mkdir(State(cfg): State<AppState>, user: User, Json(req): Json<CreateReq>) -> ApiResult<Json<String>> {
    ensure_writable(&cfg)?;
    blocking(move || {
        let path = fsops::create_dir(&cfg.root, &req)?;
        activity!(user, "create folder", path, "done");
        Ok(Json(path))
    })
    .await
}

async fn touch(State(cfg): State<AppState>, user: User, Json(req): Json<CreateReq>) -> ApiResult<Json<String>> {
    ensure_writable(&cfg)?;
    blocking(move || {
        let path = fsops::create_file(&cfg.root, &req)?;
        activity!(user, "create file", path, "done");
        Ok(Json(path))
    })
    .await
}

async fn rename(State(cfg): State<AppState>, user: User, Json(req): Json<RenameReq>) -> ApiResult<Json<String>> {
    ensure_writable(&cfg)?;
    blocking(move || {
        let to = fsops::rename(&cfg.root, &req)?;
        activity!(user, "rename", path = req.path, to, "done");
        Ok(Json(to))
    })
    .await
}

async fn delete(State(cfg): State<AppState>, user: User, Json(req): Json<DeleteReq>) -> ApiResult<Json<Job>> {
    ensure_writable(&cfg)?;
    Ok(run_job(&cfg, user, "delete", req.paths, None, fsops::delete).await)
}

fn trash_enabled(cfg: &Config) -> bool {
    cfg.trash && !cfg.read_only
}

fn ensure_trash(cfg: &Config) -> ApiResult<()> {
    ensure_writable(cfg)?;
    if cfg.trash {
        Ok(())
    } else {
        Err(ApiError::forbidden("The Trash is turned off"))
    }
}

async fn trash_list(State(cfg): State<AppState>) -> ApiResult<Json<Vec<TrashItem>>> {
    ensure_trash(&cfg)?;
    blocking(move || trash::list(&cfg.root)).await.map(Json)
}

async fn trash_move(State(cfg): State<AppState>, user: User, Json(req): Json<DeleteReq>) -> ApiResult<Json<Job>> {
    ensure_trash(&cfg)?;
    Ok(run_job(&cfg, user, "trash", req.paths, None, trash::trash).await)
}

async fn trash_restore(State(cfg): State<AppState>, user: User, Json(req): Json<TrashReq>) -> ApiResult<Json<Job>> {
    ensure_trash(&cfg)?;
    Ok(run_job(&cfg, user, "restore", req.ids, None, trash::restore).await)
}

async fn trash_purge(State(cfg): State<AppState>, user: User, Json(req): Json<TrashReq>) -> ApiResult<Json<Job>> {
    ensure_trash(&cfg)?;
    Ok(run_job(&cfg, user, "delete from trash", req.ids, None, trash::purge).await)
}

async fn trash_empty(State(cfg): State<AppState>, user: User) -> ApiResult<Json<Job>> {
    ensure_trash(&cfg)?;
    Ok(run_job(&cfg, user, "empty trash", Vec::new(), None, |root, _, task| trash::empty(root, task)).await)
}

async fn transfer(State(cfg): State<AppState>, user: User, Json(req): Json<TransferReq>) -> ApiResult<Json<Job>> {
    ensure_writable(&cfg)?;
    let TransferReq { paths, dest, op } = req;
    let (c, to) = (cfg.clone(), dest.clone());
    let dir = blocking(move || fsops::open_dest(&c.root, &to)).await?;
    let action = match op {
        TransferOp::Copy => "copy",
        TransferOp::Move => "move",
    };
    let work = move |root: &Root, paths: &[String], task: &Task| fsops::transfer(root, paths, &dir, op, task);
    Ok(run_job(&cfg, user, action, paths, Some(dest), work).await)
}

/// Streams a file with Range/ETag support. `inline=true` is used for
/// previews; those responses are sandboxed so uploaded HTML/SVG cannot run
/// script against this origin.
async fn download(State(cfg): State<AppState>, Query(q): Query<DownloadQuery>, req: Request) -> ApiResult<Response> {
    let name = shown(vname(&fsops::normalize_virtual(&q.path)?));
    let path = q.path.clone();
    let (file, _) = blocking(move || fsops::open_file(&cfg.root, &path)).await?;
    // Decided by name, not by the response: a 304 (cache revalidation) has
    // no Content-Type, and the browser applies its headers to the cached copy.
    let is_pdf = Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
    let mime = mime_guess::from_path(&name).first_or_octet_stream();

    // Serve the file that was just opened and checked: it is reopened
    // through its descriptor, not looked up by its path again.
    let res = match ServeFile::new_with_mime(confined::fd_path(&file), &mime).oneshot(req).await {
        Ok(r) => r,
        Err(never) => match never {},
    };
    drop(file);
    let mut res = res.map(Body::new);

    let disposition = format!(
        "{}; filename*=UTF-8''{}",
        if q.inline { "inline" } else { "attachment" },
        percent_encoding::utf8_percent_encode(&name, percent_encoding::NON_ALPHANUMERIC)
    );
    let headers = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if q.inline && is_pdf {
        // Browsers' PDF viewers refuse to run in a sandboxed document, and
        // run PDF scripts in their own isolated viewer anyway. Allow the app
        // (only) to frame it for the preview panel.
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("frame-ancestors 'self'"));
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    } else {
        headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
    }
    Ok(res)
}

/// Deletes an upload's temp file when dropped, unless disarmed. This also
/// covers a request that is cancelled mid-upload (its future is dropped).
struct TempGuard {
    dir: Arc<Dir>,
    name: Option<OsString>,
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            let _ = self.dir.unlink(&name);
        }
    }
}

/// How long an upload may go without receiving any data.
const UPLOAD_STALL: std::time::Duration = std::time::Duration::from_secs(60);

fn valid_sha256(raw: &str) -> ApiResult<String> {
    let hex = raw.to_ascii_lowercase();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hex)
    } else {
        Err(ApiError::bad_request("Invalid checksum"))
    }
}

fn ensure_within_limit(cfg: &Config, size: u64) -> ApiResult<()> {
    if cfg.max_upload > 0 && size > cfg.max_upload {
        return Err(ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "The file is larger than the upload limit"));
    }
    Ok(())
}

/// Whether `size` more bytes fit where `dir` is. (Some volumes don't know.)
fn ensure_space(dir: &Dir, size: u64) -> ApiResult<()> {
    if fsops::disk_info(dir).is_some_and(|s| s.total > 0 && s.available < size) {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "Not enough free space"));
    }
    Ok(())
}

/// Whether an upload could work, asked before its data is sent: an upload
/// that is refused while the browser is still sending may look like a broken
/// connection to it. With `sha256`, returns the file's virtual path if an
/// earlier attempt did arrive.
async fn upload_check(
    State(cfg): State<AppState>,
    Query(q): Query<UploadCheckQuery>,
) -> ApiResult<Json<Option<String>>> {
    ensure_writable(&cfg)?;
    ensure_within_limit(&cfg, q.size)?;
    let sha256 = q.sha256.as_deref().map(valid_sha256).transpose()?;
    let (subdirs, name) = fsops::split_upload_path(&q.rel)?;
    let subdirs: Vec<OsString> = subdirs.into_iter().map(OsString::from).collect();
    blocking(move || {
        if let Some(sha256) = sha256 {
            let vdir = upload_dir(&q.path, &subdirs)?;
            // Without its folder, it can't be there.
            if let Ok(dir) = fsops::open_dir(&cfg.root, &vdir) {
                if let Some(found) = fsops::find_identical(&dir, name.as_ref(), q.size, &sha256) {
                    return Ok(Some(vjoin(&vdir, &fsops::encode_name(&found))));
                }
            }
        }
        ensure_space(&fsops::nearest_dir(&cfg.root, &q.path, &subdirs)?, q.size)?;
        Ok(None)
    })
    .await
    .map(Json)
}

/// The virtual path of the folder `subdirs` below `base`.
fn upload_dir(base: &str, subdirs: &[OsString]) -> ApiResult<String> {
    Ok(subdirs.iter().fold(fsops::normalize_virtual(base)?, |acc, d| vjoin(&acc, &fsops::encode_name(d))))
}

/// Uploads one file sent as the raw request body, and only puts it in place
/// if it arrived complete: the size and SHA-256 the client announced must
/// match what was received. Until then it is a hidden temp file, which is
/// deleted if anything goes wrong (including the client going away).
/// Returns the file's virtual path.
async fn upload(
    State(cfg): State<AppState>,
    user: User,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> ApiResult<Json<String>> {
    use futures_util::StreamExt;
    use sha2::{Digest, Sha256};

    ensure_writable(&cfg)?;
    let expected = valid_sha256(&q.sha256)?;
    ensure_within_limit(&cfg, q.size)?;
    let (subdirs, name) = fsops::split_upload_path(&q.rel)?;
    let subdirs: Vec<OsString> = subdirs.into_iter().map(OsString::from).collect();
    let vdir = upload_dir(&q.path, &subdirs)?;
    let base = q.path.clone();
    let dir = Arc::new(blocking(move || fsops::make_dirs(&cfg.root, &base, &subdirs)).await?);
    if q.retry {
        // Before looking for space, which the finished file may have taken.
        let (d, name, sha256) = (dir.clone(), name.clone(), expected.clone());
        let found = blocking(move || Ok(fsops::find_identical(&d, name.as_ref(), q.size, &sha256))).await?;
        if let Some(found) = found {
            return Ok(Json(vjoin(&vdir, &fsops::encode_name(&found))));
        }
    }
    let d = dir.clone();
    // The guard is made along with the file: if the client goes away before
    // this returns, dropping the result deletes the file.
    let size = q.size;
    let (file, tmp, mut guard) = blocking(move || {
        ensure_space(&d, size)?; // Say so now, not when the disk is full.
        let (file, tmp) = fsops::create_temp(&d)?;
        let guard = TempGuard { dir: d, name: Some(tmp.clone()) };
        Ok((file, tmp, guard))
    })
    .await?;

    // A damaged or cut-off upload is worth retrying, so it gets 422.
    let damaged = |m: &str| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, m);
    let mut file = tokio::fs::File::from_std(file);
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut stream = body.into_data_stream();
    loop {
        let next = tokio::time::timeout(UPLOAD_STALL, stream.next())
            .await
            .map_err(|_| ApiError::new(StatusCode::REQUEST_TIMEOUT, "The upload stalled"))?;
        let Some(chunk) = next else { break };
        let chunk = chunk.map_err(|_| damaged("The upload was interrupted"))?;
        received += chunk.len() as u64;
        if received > q.size {
            return Err(damaged("More data arrived than announced"));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
    }
    if received != q.size {
        return Err(damaged("The upload was incomplete"));
    }
    if fsops::hex(&hasher.finalize()) != expected {
        return Err(damaged("The checksum does not match: the file was damaged on the way"));
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    let path = blocking(move || {
        let name = OsString::from(name);
        let vpath = |name: &OsString| vjoin(&vdir, &fsops::encode_name(name));
        // The earlier attempt may have been finishing until now.
        let existing = if q.retry { fsops::find_identical(&dir, &name, size, &expected) } else { None };
        let path = match existing {
            Some(existing) => {
                let _ = dir.unlink(&tmp);
                vpath(&existing)
            }
            // Never replaces an existing file, even one created meanwhile.
            None => {
                let path = vpath(&fsops::rename_unique(&dir, &tmp, &dir, &name)?);
                activity!(user, "upload", path, size, "done");
                path
            }
        };
        dir.sync()?; // The name; the content is synced already.
        Ok(path)
    })
    .await?;
    guard.name = None;
    Ok(Json(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_parse() {
        let p = parse_places("Docs=/docs, Media = /media ,bad,x=relative");
        assert_eq!(p.len(), 2);
        assert_eq!(p[1].name, "Media");
        assert_eq!(p[1].path, "/media");
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs.iter().map(|(k, v)| (header::HeaderName::from_static(k), HeaderValue::from_static(v))).collect()
    }

    #[test]
    fn host_names() {
        assert_eq!(host_without_port("example.com:8080"), "example.com");
        assert_eq!(host_without_port("example.com"), "example.com");
        assert_eq!(host_without_port("[::1]:8080"), "[::1]");
        assert_eq!(host_without_port("[::1]"), "[::1]");
        assert_eq!(host_without_port("::1"), "::1");
    }

    #[test]
    fn cross_site_writes_are_refused() {
        let host = Some("files.example.com");
        let post = &Method::POST;
        // Same origin, by fetch metadata or by Origin header.
        assert!(check_request(post, host, &headers(&[("sec-fetch-site", "same-origin")]), &[]).is_ok());
        assert!(check_request(post, host, &headers(&[("origin", "https://files.example.com")]), &[]).is_ok());
        assert!(check_request(
            post,
            Some("Files.Example.com"),
            &headers(&[("origin", "https://files.example.com")]),
            &[]
        )
        .is_ok());
        // Non-browser clients send neither.
        assert!(check_request(post, host, &headers(&[]), &[]).is_ok());
        // Another site.
        assert!(check_request(post, host, &headers(&[("sec-fetch-site", "cross-site")]), &[]).is_err());
        assert!(check_request(post, host, &headers(&[("sec-fetch-site", "same-site")]), &[]).is_err());
        assert!(check_request(post, host, &headers(&[("origin", "https://evil.example")]), &[]).is_err());
        assert!(check_request(post, host, &headers(&[("origin", "null")]), &[]).is_err());
        assert!(check_request(post, None, &headers(&[("origin", "https://files.example.com")]), &[]).is_err());
        // Reads are not affected.
        assert!(check_request(&Method::GET, host, &headers(&[("sec-fetch-site", "cross-site")]), &[]).is_ok());
    }

    #[test]
    fn unknown_hosts_are_refused_when_configured() {
        let allowed = vec!["files.example.com".to_string(), "localhost".to_string()];
        let get = &Method::GET;
        assert!(check_request(get, Some("files.example.com"), &headers(&[]), &allowed).is_ok());
        assert!(check_request(get, Some("localhost:8080"), &headers(&[]), &allowed).is_ok());
        assert!(check_request(get, Some("FILES.example.com:443"), &headers(&[]), &allowed).is_ok());
        assert!(check_request(get, Some("rebind.evil.example"), &headers(&[]), &allowed).is_err());
        assert!(check_request(get, None, &headers(&[]), &allowed).is_err());
        // Without a list, any host is accepted.
        assert!(check_request(get, Some("anything"), &headers(&[]), &[]).is_ok());
    }

    #[test]
    fn health_check_address() {
        let addr = |bind: &str| health_addr(bind.parse().unwrap()).to_string();
        assert_eq!(addr("[::]:8080"), "127.0.0.1:8080");
        assert_eq!(addr("0.0.0.0:9000"), "127.0.0.1:9000");
        assert_eq!(addr("[::1]:8080"), "[::1]:8080");
        assert_eq!(addr("192.168.1.5:8080"), "192.168.1.5:8080");
    }

    /// Answers one connection with `reply`. The thread returns the request.
    fn answer_once(reply: &'static str) -> (SocketAddr, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let n = conn.read(&mut request).unwrap();
            conn.write_all(reply.as_bytes()).unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        (addr, thread)
    }

    #[test]
    fn health_check_asks_healthz() {
        let (addr, server) = answer_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        assert!(healthcheck(addr).is_ok());
        assert!(server.join().unwrap().starts_with("GET /healthz HTTP/1.1\r\n"));

        let (addr, _) = answer_once("HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\r\n");
        assert!(healthcheck(addr).is_err());

        // Nothing listening (the port is free again once the listener is dropped).
        let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(healthcheck(addr).is_err());
    }

    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn only_inline_scripts_are_hashed() {
        let html = "<script src=\"x.js\"></script>\n<script type=\"module\">\r\nrun();\n</script>";
        // printf '\nrun();\n' | openssl dgst -sha256 -binary | base64
        assert_eq!(inline_script_hashes(html), ["'sha256-8Nic6TNoKbU2fN/Yduzc28MgjFgcikm6fSU0x0dR3EU='"]);
        assert!(inline_script_hashes("<p>no scripts</p>").is_empty());
    }

    // Requests through the whole server.

    use axum::body::{to_bytes, Bytes};
    use futures_util::{stream, StreamExt};
    use sha2::{Digest, Sha256};
    use std::fs;

    fn config(root: &Path) -> Config {
        Config {
            root: Root::open(root, trash::DIR).unwrap(),
            root_name: "Storage".into(),
            read_only: false,
            trash: true,
            trash_days: 30,
            places: Vec::new(),
            upload_parallel: 3,
            max_upload: 0,
            allowed_hosts: Vec::new(),
            user_header: None,
            jobs: Jobs::new(),
            app_csp: HeaderValue::from_static("default-src 'self'"),
            version: None,
            commit: None,
        }
    }

    /// A server for a folder with `docs/a.txt` in it.
    struct Server {
        tmp: tempfile::TempDir,
        app: Router,
    }

    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    impl Reply {
        fn header(&self, name: &str) -> &str {
            self.headers.get(name).map_or("", |v| v.to_str().unwrap())
        }

        /// The path an upload got.
        fn path(&self) -> String {
            assert_eq!(self.status, StatusCode::OK, "{}", String::from_utf8_lossy(&self.body));
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    impl Server {
        fn new() -> Server {
            Server::with(|_| {})
        }

        fn with(change: impl FnOnce(&mut Config)) -> Server {
            let tmp = tempfile::tempdir().unwrap();
            fs::create_dir(tmp.path().join("docs")).unwrap();
            fs::write(tmp.path().join("docs/a.txt"), b"hello").unwrap();
            let mut cfg = config(tmp.path());
            change(&mut cfg);
            let app = app(Arc::new(cfg), Path::new("/nonexistent"));
            Server { tmp, app }
        }

        fn request(&self, req: Request) -> impl std::future::Future<Output = Reply> {
            let app = self.app.clone();
            async move {
                let (head, body) = app.oneshot(req).await.unwrap().into_parts();
                let body = to_bytes(body, usize::MAX).await.unwrap().to_vec();
                Reply { status: head.status, headers: head.headers, body }
            }
        }

        async fn get(&self, uri: &str, headers: &[(&str, &str)]) -> Reply {
            let req = headers.iter().fold(Request::get(uri), |r, (k, v)| r.header(*k, *v));
            self.request(req.body(Body::empty()).unwrap()).await
        }

        /// Upload `body` to /docs, announced as `size` bytes of `announced`.
        fn put(&self, rel: &str, announced: &[u8], body: Body) -> impl std::future::Future<Output = Reply> {
            let (size, sha256) = (announced.len(), fsops::hex(&Sha256::digest(announced)));
            let uri = format!("/api/upload?path=/docs&rel={rel}&size={size}&sha256={sha256}");
            self.request(Request::put(uri).body(body).unwrap())
        }

        fn read(&self, path: &str) -> Vec<u8> {
            fs::read(self.tmp.path().join(path)).unwrap()
        }

        /// Everything in /docs, also what listings hide.
        fn docs(&self) -> Vec<String> {
            let entries = fs::read_dir(self.tmp.path().join("docs")).unwrap();
            let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    #[tokio::test]
    async fn uploads_arrive_and_never_replace() {
        let s = Server::new();
        assert_eq!(s.put("new.txt", b"data", "data".into()).await.path(), "/docs/new.txt");
        assert_eq!(s.read("docs/new.txt"), b"data");
        assert_eq!(s.put("empty", b"", Body::empty()).await.path(), "/docs/empty");
        assert_eq!(s.put("sub/deep/x.txt", b"x", "x".into()).await.path(), "/docs/sub/deep/x.txt");
        assert_eq!(s.put("a.txt", b"other", "other".into()).await.path(), "/docs/a (1).txt");
        assert_eq!(s.read("docs/a.txt"), b"hello");
        // The path that comes back leads to the file, whatever its name.
        let odd = s.put("%F4%8F%BB%A9.txt", b"odd", "odd".into()).await.path();
        let uri = format!(
            "/api/download?path={}",
            percent_encoding::utf8_percent_encode(&odd, percent_encoding::NON_ALPHANUMERIC)
        );
        assert_eq!(s.get(&uri, &[]).await.body, b"odd");
    }

    #[tokio::test]
    async fn damaged_uploads_leave_nothing_behind() {
        let s = Server::new();
        let cut_off = || {
            let start = stream::iter([Ok(Bytes::from("da")), Err(std::io::Error::other("connection lost"))]);
            Body::from_stream(start)
        };
        for (what, body) in [
            ("another checksum", Body::from("dada")),
            ("too short", "dat".into()),
            ("too long", "data!".into()),
            ("cut off", cut_off()),
        ] {
            let r = s.put("new.txt", b"data", body).await;
            assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}");
            assert_eq!(s.docs(), ["a.txt"], "{what}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_upload_ends() {
        let s = Server::new();
        let body = stream::iter([Ok::<_, std::io::Error>(Bytes::from("da"))]).chain(stream::pending());
        let r = s.put("new.txt", b"data", Body::from_stream(body)).await;
        assert_eq!(r.status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(s.docs(), ["a.txt"]);
    }

    #[tokio::test]
    async fn an_upload_whose_client_went_away_leaves_nothing_behind() {
        let s = Server::new();
        // At once, also before the request learns that its temp file exists,
        // and a moment later, when data is arriving.
        for wait in [0, 0, 0, 0, 0, 0, 0, 0, 1, 5] {
            let body = stream::iter([Ok::<_, std::io::Error>(Bytes::from("da"))]).chain(stream::pending());
            let upload = tokio::spawn(s.put("new.txt", b"data", Body::from_stream(body)));
            while s.docs().len() == 1 {
                tokio::task::yield_now().await;
            }
            if wait > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            }
            // The server drops the request when the connection closes.
            upload.abort();
            assert!(upload.await.is_err_and(|e| e.is_cancelled()));
            // The file system's threads may still be finishing.
            let gone = async {
                while s.docs() != ["a.txt"] {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            };
            let gone = tokio::time::timeout(std::time::Duration::from_secs(5), gone).await;
            assert!(gone.is_ok(), "left behind after {wait} ms: {:?}", s.docs());
        }
    }

    #[tokio::test]
    async fn a_retried_upload_that_did_arrive_is_not_doubled() {
        let s = Server::new();
        assert_eq!(s.put("a.txt&retry=true", b"hello", "hello".into()).await.path(), "/docs/a.txt");
        assert_eq!(s.docs(), ["a.txt"]);
        // Other content is another file, and without `retry` so is the same.
        assert_eq!(s.put("a.txt&retry=true", b"other", "other".into()).await.path(), "/docs/a (1).txt");
        assert_eq!(s.put("a.txt", b"hello", "hello".into()).await.path(), "/docs/a (2).txt");
        assert_eq!(s.docs(), ["a (1).txt", "a (2).txt", "a.txt"]);
    }

    #[tokio::test]
    async fn a_walk_ends_when_its_client_goes_away() {
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let (ended, wait_ended) = tokio::sync::oneshot::channel();
        let request = tokio::spawn(walk(move |stop| {
            started.send(()).unwrap();
            // (Not forever, so that the test can fail.)
            for _ in 0..5000 {
                if stop.load(Ordering::Relaxed) {
                    ended.send(()).unwrap();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Ok(())
        }));
        wait_started.await.unwrap();
        request.abort();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), wait_ended).await;
        assert!(ended.is_ok_and(|e| e.is_ok()));
        // One that is waited for isn't told to stop.
        assert!(!walk(|stop| Ok(stop.load(Ordering::Relaxed))).await.unwrap());
    }

    #[tokio::test]
    async fn uploads_that_are_not_allowed() {
        let s = Server::with(|c| c.max_upload = 4);
        assert_eq!(s.put("big", b"12345", "12345".into()).await.status, StatusCode::PAYLOAD_TOO_LARGE);
        let info: Info = serde_json::from_slice(&s.get("/api/info", &[]).await.body).unwrap();
        assert_eq!(info.max_upload, 4);
        assert_eq!(s.put("fits", b"1234", "1234".into()).await.path(), "/docs/fits");
        assert_eq!(s.put("../out", b"x", "x".into()).await.status, StatusCode::BAD_REQUEST);
        assert_eq!(s.put("a.txt/x", b"x", "x".into()).await.status, StatusCode::CONFLICT);
        let bad_sum = Request::put("/api/upload?path=/docs&rel=x&size=1&sha256=abc").body("x".into()).unwrap();
        assert_eq!(s.request(bad_sum).await.status, StatusCode::BAD_REQUEST);
        let sha = fsops::hex(&Sha256::digest(b"x"));
        let foreign = Request::put(format!("/api/upload?path=/docs&rel=x&size=1&sha256={sha}"))
            .header("sec-fetch-site", "cross-site")
            .body("x".into())
            .unwrap();
        assert_eq!(s.request(foreign).await.status, StatusCode::FORBIDDEN);
        assert_eq!(s.docs(), ["a.txt", "fits"]);
    }

    #[tokio::test]
    async fn an_upload_that_does_not_fit_is_refused_at_once() {
        let s = Server::new();
        let uri = format!("/api/upload?path=/docs&rel=big&size={}&sha256={}", u64::MAX / 2, "0".repeat(64));
        // Its data never comes: the answer doesn't wait for it.
        let body = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        let r = s.request(Request::put(uri).body(body).unwrap()).await;
        assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(s.docs(), ["a.txt"]);
    }

    #[tokio::test]
    async fn uploads_can_be_checked_first() {
        let s = Server::with(|c| c.max_upload = u64::MAX / 2);
        let check = |rel: &str, size: u64, more: String| {
            let uri = format!("/api/upload/check?path=/docs&rel={rel}&size={size}{more}");
            let s = &s;
            async move {
                let r = s.get(&uri, &[]).await;
                (r.status, serde_json::from_slice::<Option<String>>(&r.body).ok().flatten())
            }
        };
        assert_eq!(check("new/deep/x", 5, String::new()).await, (StatusCode::OK, None));
        assert_eq!(s.docs(), ["a.txt"], "a check creates nothing");
        assert_eq!(check("x", u64::MAX / 2, String::new()).await.0, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(check("new/x", u64::MAX / 2, String::new()).await.0, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(check("x", u64::MAX, String::new()).await.0, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(check("../x", 5, String::new()).await.0, StatusCode::BAD_REQUEST);
        // Did an earlier attempt arrive?
        let sha = |b: &[u8]| format!("&sha256={}", fsops::hex(&Sha256::digest(b)));
        assert_eq!(check("a.txt", 5, sha(b"hello")).await, (StatusCode::OK, Some("/docs/a.txt".into())));
        assert_eq!(check("a.txt", 5, sha(b"other")).await, (StatusCode::OK, None));
        assert_eq!(check("new/a.txt", 5, sha(b"hello")).await, (StatusCode::OK, None));
    }

    /// Its data isn't needed again, nor space for it.
    #[tokio::test]
    async fn a_retry_finds_the_file_before_anything_else() {
        let s = Server::new();
        let body = Body::from_stream(stream::pending::<Result<Bytes, std::io::Error>>());
        assert_eq!(s.put("a.txt&retry=true", b"hello", body).await.path(), "/docs/a.txt");
        assert_eq!(s.docs(), ["a.txt"]);
    }

    #[tokio::test]
    async fn long_operations_are_jobs() {
        let s = Server::new();
        let post = |uri: &str, body: &str| {
            let req = Request::post(uri).header("content-type", "application/json");
            s.request(req.body(Body::from(body.to_string())).unwrap())
        };
        let job = |r: Reply| -> Job {
            assert_eq!(r.status, StatusCode::OK, "{}", String::from_utf8_lossy(&r.body));
            serde_json::from_slice(&r.body).unwrap()
        };
        let copy = r#"{"paths":["/docs/a.txt","/docs/none"],"dest":"/","op":"copy"}"#;
        let started = job(post("/api/transfer", copy).await);
        // Short ones are over with the first answer.
        let report = started.report.clone().unwrap();
        assert_eq!((report.done, report.errors.len(), report.cancelled), (1, 1, false));
        assert_eq!((started.items, started.items_done, started.entries, started.bytes), (2, 1, 1, 5));
        assert_eq!(s.read("a.txt"), b"hello");
        // Asked for again, and cancelled too late.
        let uri = format!("/api/jobs/{}", started.id);
        assert_eq!(job(s.get(&uri, &[]).await), started);
        assert_eq!(job(post(&format!("{uri}/cancel"), "").await), started);
        assert_eq!(s.get("/api/jobs/x", &[]).await.status, StatusCode::NOT_FOUND);
        assert_eq!(post("/api/jobs/x/cancel", "").await.status, StatusCode::NOT_FOUND);

        // What can't start says so right away.
        let nowhere = r#"{"paths":["/docs/a.txt"],"dest":"/none","op":"move"}"#;
        assert_eq!(post("/api/transfer", nowhere).await.status, StatusCode::NOT_FOUND);

        let trashed = job(post("/api/trash", r#"{"paths":["/a.txt"]}"#).await).report.unwrap().ids;
        let ids = serde_json::json!({ "ids": trashed }).to_string();
        assert_eq!(job(post("/api/trash/restore", &ids).await).report.unwrap().ids, ["/a.txt"]);
        assert_eq!(job(post("/api/trash", r#"{"paths":["/a.txt"]}"#).await).items_done, 1);
        assert_eq!(job(post("/api/trash/empty", "").await).report.unwrap().done, 1);
        assert_eq!(job(post("/api/delete", r#"{"paths":["/docs"]}"#).await).entries, 2);
        assert!(!s.tmp.path().join("docs").exists());
    }

    #[tokio::test]
    async fn the_user_comes_from_the_configured_header_only() {
        let user = |header: Option<HeaderName>| async move {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = config(tmp.path());
            cfg.user_header = header;
            let (mut parts, ()) = Request::get("/").header("x-forwarded-user", "amy").body(()).unwrap().into_parts();
            let Ok(User(name)) = User::from_request_parts(&mut parts, &Arc::new(cfg)).await;
            name
        };
        assert_eq!(user(Some("X-Forwarded-User".parse().unwrap())).await.as_deref(), Some("amy"));
        assert_eq!(user(Some("X-Other".parse().unwrap())).await, None);
        assert_eq!(user(None).await, None);
    }

    #[tokio::test]
    async fn browsers_ask_whether_what_they_kept_is_current() {
        let s = Server::new();
        let uri = "/api/download?path=/docs/a.txt&inline=true&v=1-5";
        let r = s.get(uri, &[]).await;
        assert_eq!((r.status, r.header("cache-control")), (StatusCode::OK, "private, no-cache"));
        let r = s.get(uri, &[("if-none-match", r.header("etag"))]).await;
        assert_eq!((r.status, r.header("cache-control")), (StatusCode::NOT_MODIFIED, "private, no-cache"));
        assert_eq!(s.get("/", &[]).await.header("cache-control"), "no-cache");
    }

    #[tokio::test]
    async fn read_only_mode_changes_nothing() {
        let s = Server::with(|c| c.read_only = true);
        let stale = s.tmp.path().join("docs/.narwhal-upload-1-1.part");
        fs::write(&stale, b"x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
        fs::File::options().write(true).open(&stale).unwrap().set_modified(old).unwrap();

        assert_eq!(s.put("sub/new.txt", b"x", "x".into()).await.status, StatusCode::FORBIDDEN);
        let list = s.get("/api/list?path=/docs", &[]).await;
        let list: Listing = serde_json::from_slice(&list.body).unwrap();
        assert_eq!(list.entries.len(), 1, "the leftover is hidden");
        assert_eq!(s.docs(), [".narwhal-upload-1-1.part", "a.txt"], "but not removed");
        assert_eq!(s.get("/api/download?path=/docs/a.txt", &[]).await.body, b"hello");
    }

    #[tokio::test]
    async fn downloads() {
        let s = Server::new();
        let r = s.get("/api/download?path=/docs/a.txt", &[]).await;
        assert_eq!((r.status, r.body.as_slice()), (StatusCode::OK, &b"hello"[..]));
        assert_eq!(r.header("content-type"), "text/plain");
        assert_eq!(r.header("content-disposition"), "attachment; filename*=UTF-8''a%2Etxt");

        let part = s.get("/api/download?path=/docs/a.txt", &[("range", "bytes=1-3")]).await;
        assert_eq!((part.status, part.body.as_slice()), (StatusCode::PARTIAL_CONTENT, &b"ell"[..]));
        assert_eq!(part.header("content-range"), "bytes 1-3/5");

        let same = [("if-modified-since", r.header("last-modified"))];
        let r = s.get("/api/download?path=/docs/a.txt", &same).await;
        assert_eq!((r.status, r.body.len()), (StatusCode::NOT_MODIFIED, 0));
        assert_eq!(r.header("content-security-policy"), "sandbox", "applies to the cached copy");

        for (path, status) in [("/docs", 400), ("/docs/none", 404), ("/../etc/passwd", 403)] {
            assert_eq!(s.get(&format!("/api/download?path={path}"), &[]).await.status.as_u16(), status, "{path}");
        }
    }

    /// An uploaded page must not run scripts as the app.
    #[tokio::test]
    async fn previews_are_sandboxed() {
        let s = Server::new();
        for name in ["x.html", "x.svg", "x.pdf", "x.PDF", "x.pdf.html"] {
            fs::write(s.tmp.path().join("docs").join(name), b"<script>alert(1)</script>").unwrap();
            for inline in [true, false] {
                let r = s.get(&format!("/api/download?path=/docs/{name}&inline={inline}"), &[]).await;
                assert_eq!(r.status, StatusCode::OK);
                assert_eq!(r.header("x-content-type-options"), "nosniff");
                assert!(r.header("content-disposition").starts_with(if inline { "inline" } else { "attachment" }));
                // Only the app may frame a PDF; nothing may frame the rest.
                let pdf = inline && name.to_lowercase().ends_with(".pdf");
                let expected = if pdf { ("frame-ancestors 'self'", "SAMEORIGIN") } else { ("sandbox", "DENY") };
                let sent = (r.header("content-security-policy"), r.header("x-frame-options"));
                assert_eq!(sent, expected, "{name} inline={inline}");
                assert!(!pdf || r.header("content-type") == "application/pdf");
            }
        }
    }
}
