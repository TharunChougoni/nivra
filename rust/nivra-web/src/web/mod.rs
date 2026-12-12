//! Same-origin authenticated projections and stateless offline research only.
//! Backtests never open host paths, journals, credentials or trading controls.
use crate::dashboard_host::DashboardPublicHost;
use crate::settings::DashboardSettings;
use crate::{LIVE_ENABLED, Result, digest, millis};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
mod router;
mod series;
mod v1;
use nivra_core::feature_store::FeatureStore;
pub use series::{EquityCheckpoint, EquitySeries, SleeveCheckpoint};
use std::{
    borrow::Cow,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};
pub use v1::series::ArchiveConnector;
pub use v1::{ViewBuild, publish_built_summary, publish_summary, refresh_prepared_summary};
const MAX_BODY: usize = 12 * 1024 * 1024;
struct Asset {
    bytes: &'static [u8],
    gz: Vec<u8>,
    etag: String,
}
fn gzip(bytes: &[u8], level: u32) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
    encoder.write_all(bytes).expect("in-memory compression");
    encoder.finish().expect("in-memory compression")
}
fn make_asset(bytes: &'static [u8]) -> Asset {
    Asset {
        bytes,
        gz: gzip(bytes, 9),
        etag: format!("\"{:.16}\"", &digest(bytes)[..16]),
    }
}
macro_rules! v2_file {
    ($name:literal, $kind:literal) => {
        ($name, $kind, include_bytes!(concat!("v2/bundle/", $name)))
    };
}
const V2: &[(&str, &str, &[u8])] = &[
    v2_file!("index.html", "text/html; charset=utf-8"),
    v2_file!("app.js", "text/javascript; charset=utf-8"),
    v2_file!("uPlot.esm.js", "text/javascript; charset=utf-8"),
    v2_file!("Charts.js", "text/javascript; charset=utf-8"),
    v2_file!("app.css", "text/css; charset=utf-8"),
    v2_file!("inter.woff2", "font/woff2"),
    v2_file!("SOURCES.md", "text/markdown; charset=utf-8"),
    v2_file!("LICENSES.txt", "text/plain; charset=utf-8"),
];
fn v2_asset(path: &str) -> Option<(&'static str, &'static Asset)> {
    static ASSETS: OnceLock<Vec<Asset>> = OnceLock::new();
    let name = match path {
        "/" => "index.html",
        "/app.js" => "app.js",
        "/app.css" => "app.css",
        "/uPlot.esm.js" => "uPlot.esm.js",
        "/Charts.js" => "Charts.js",
        "/inter.woff2" => "inter.woff2",
        "/SOURCES.md" => "SOURCES.md",
        "/LICENSES.txt" => "LICENSES.txt",
        _ => return None,
    };
    let index = V2.iter().position(|(file, _, _)| *file == name)?;
    let assets = ASSETS.get_or_init(|| V2.iter().map(|(_, _, bytes)| make_asset(bytes)).collect());
    Some((V2[index].1, &assets[index]))
}
fn asset_reply(
    head: &str,
    kind: &'static str,
    asset: &Asset,
    cache: Cow<'static, str>,
) -> Response {
    let matched = values(head, "if-none-match") == [asset.etag.as_str()];
    let mut reply = response(
        if matched {
            "304 Not Modified"
        } else {
            "200 OK"
        },
        kind,
        b"",
    );
    reply.cache = cache;
    reply.etag = Some(asset.etag.clone());
    reply.vary = true;
    if !matched {
        if accepts_gzip(head) {
            reply.body = asset.gz.clone();
            reply.encoding = Some("gzip");
        } else {
            reply.body = asset.bytes.to_vec();
        }
    }
    reply
}
fn accepts_gzip(head: &str) -> bool {
    values(head, "accept-encoding")
        .first()
        .is_some_and(|value| {
            value.split(',').any(|part| {
                let mut params = part.trim().split(';');
                params
                    .next()
                    .is_some_and(|name| name.trim().eq_ignore_ascii_case("gzip"))
                    && params.all(|p| {
                        p.trim()
                            .strip_prefix("q=")
                            .is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0))
                    })
            })
        })
}
fn values<'a>(request: &'a str, name: &str) -> Vec<&'a str> {
    request
        .split("\r\n")
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect()
}
fn local_host(request: &str, public_host: Option<&str>) -> bool {
    let hosts = values(request, "host");
    hosts == ["127.0.0.1:8771"] || public_host.is_some_and(|host| hosts == [host])
}
fn authorized(request: &str, token: &str, public_host: Option<&str>) -> bool {
    let auth = values(request, "authorization");
    local_host(request, public_host)
        && auth.len() == 1
        && constant_eq(auth[0].as_bytes(), format!("Bearer {token}").as_bytes())
}
fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |v, (x, y)| v | (x ^ y)) == 0
}
pub(super) struct Response {
    pub(super) code: &'static str,
    pub(super) kind: &'static str,
    pub(super) body: Vec<u8>,
    pub(super) cache: Cow<'static, str>,
    pub(super) etag: Option<String>,
    pub(super) encoding: Option<&'static str>,
    pub(super) vary: bool,
    pub(super) retry_after: Option<u64>,
    pub(super) blob_size: Option<usize>,
}

struct FailedAuthBucket {
    tokens: f64,
    last_update: Instant,
}

impl FailedAuthBucket {
    fn new(per_minute: usize) -> Self {
        Self {
            tokens: per_minute as f64,
            last_update: Instant::now(),
        }
    }

    fn check_and_record(&mut self, per_minute: usize) -> Option<u64> {
        self.refill(per_minute);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            None
        } else {
            let tokens_per_second = per_minute as f64 / 60.0;
            Some(((1.0 - self.tokens) / tokens_per_second).ceil().max(1.0) as u64)
        }
    }

    fn refill(&mut self, per_minute: usize) {
        let capacity = per_minute as f64;
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_update).as_secs_f64();
        self.last_update = now;
        let fill = elapsed * (capacity / 60.0);
        self.tokens = (self.tokens + fill).min(capacity);
    }
}

static FAILED_AUTH_BUCKET: Mutex<Option<FailedAuthBucket>> = Mutex::new(None);

/// Returns `Some(seconds)` when the failed-auth bucket is exhausted, otherwise `None`.
pub(super) fn record_failed_auth(settings: &DashboardSettings) -> Option<u64> {
    let mut lock = match FAILED_AUTH_BUCKET.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let bucket = lock.get_or_insert_with(|| FailedAuthBucket::new(settings.failed_auth_per_minute));
    bucket.check_and_record(settings.failed_auth_per_minute)
}

fn response(code: &'static str, kind: &'static str, body: impl AsRef<[u8]>) -> Response {
    Response {
        code,
        kind,
        body: body.as_ref().to_vec(),
        cache: Cow::Borrowed("no-store"),
        etag: None,
        encoding: None,
        vary: false,
        retry_after: None,
        blob_size: None,
    }
}
fn error(code: &'static str, reason: &str) -> Response {
    response(
        code,
        "application/json",
        serde_json::json!({"error":reason}).to_string(),
    )
}
fn content_length(head: &str) -> std::result::Result<usize, &'static str> {
    if !head.ends_with("\r\n\r\n") || !values(head, "transfer-encoding").is_empty() {
        return Err("invalid_request");
    }
    let lengths = values(head, "content-length");
    if lengths.len() > 1 {
        return Err("invalid_request");
    }
    match lengths.first() {
        None => Ok(0),
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            n.parse().map_err(|_| "invalid_request")
        }
        _ => Err("invalid_request"),
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BacktestInput {
    manifest: String,
    events: String,
}
fn research_available(v: &serde_json::Value) -> bool {
    v["mode"] == "research"
}
/// The session directory the dashboard's session routes read. The controller
/// holds a clone and moves it when it adopts the next dated session, so the
/// routes follow a rollover without a restart.
#[derive(Clone)]
pub struct SessionRoot(Arc<RwLock<PathBuf>>);
impl SessionRoot {
    pub fn new(directory: PathBuf) -> Self {
        Self(Arc::new(RwLock::new(directory)))
    }
    pub fn set(&self, directory: PathBuf) {
        *self
            .0
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = directory;
    }
    fn get(&self) -> PathBuf {
        self.0
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}
/// A refused request: status line, error code and an optional `Retry-After`.
type Refusal = (&'static str, &'static str, Option<u64>);
fn refusal_reply((code, reason, retry_after): Refusal) -> Response {
    let mut reply = v1::error(code, reason);
    reply.retry_after = retry_after;
    reply
}
impl Ctx {
    /// Every request state the workers share, with the optional projections
    /// absent. Chain the `with_*` methods to attach them.
    pub fn new(
        token: String,
        public_host: Option<DashboardPublicHost>,
        view: Arc<Mutex<serde_json::Value>>,
        settings: DashboardSettings,
    ) -> Self {
        Self {
            token,
            public_host,
            view,
            settings,
            session_root: None,
            features: None,
            index_features: None,
            performance_days: Arc::default(),
            equity: None,
            instrument_catalog: None,
            archive: None,
            streams: Arc::new(AtomicUsize::new(0)),
            price_batches: Arc::default(),
        }
    }
    pub fn with_session_root(mut self, session_root: SessionRoot) -> Self {
        self.session_root = Some(session_root);
        self
    }
    pub fn with_index_series(mut self, indices: Arc<Mutex<FeatureStore>>) -> Self {
        self.index_features = Some(indices);
        self
    }
    pub fn with_series(
        mut self,
        features: Arc<Mutex<FeatureStore>>,
        equity: Arc<Mutex<EquitySeries>>,
        instrument_catalog: Arc<Mutex<Option<crate::instrument_catalog::Catalog>>>,
    ) -> Self {
        self.features = Some(features);
        self.equity = Some(equity);
        self.instrument_catalog = Some(instrument_catalog);
        self
    }
    pub fn with_archive(mut self, archive: Option<ArchiveConnector>) -> Self {
        self.archive = archive.map(|connect| Arc::new(v1::ArchiveReader::new(connect)));
        self
    }
    fn public_host(&self) -> Option<&str> {
        self.public_host.as_ref().map(DashboardPublicHost::as_str)
    }
    /// The request must name this host and carry the bearer token. A wrong
    /// token spends from the shared failed-auth budget.
    fn authenticate(&self, head: &str) -> std::result::Result<(), Refusal> {
        if !local_host(head, self.public_host()) {
            return Err(("403 Forbidden", "local_host_required", None));
        }
        if authorized(head, &self.token, self.public_host()) {
            return Ok(());
        }
        match record_failed_auth(&self.settings) {
            Some(retry_after) => Err((
                "429 Too Many Requests",
                "failed_auth_rate_limited",
                Some(retry_after),
            )),
            None => Err(("401 Unauthorized", "authentication_required", None)),
        }
    }
    fn respond(&self, head: &str, body: &[u8]) -> Response {
        let line = head.split("\r\n").next().unwrap_or("");
        if values(head, "if-none-match").len() > 1 || values(head, "accept-encoding").len() > 1 {
            return if router::is_v1(line) {
                v1::error("400 Bad Request", "duplicate_cache_header")
            } else {
                error("400 Bad Request", "duplicate_cache_header")
            };
        }
        negotiate(self.route(head, line, body), head, &self.settings)
    }
    fn route(&self, head: &str, line: &str, body: &[u8]) -> Response {
        if !local_host(head, self.public_host()) {
            return if router::is_v1(line) {
                v1::error("403 Forbidden", "local_host_required")
            } else {
                error("403 Forbidden", "local_host_required")
            };
        }
        if router::is_v1(line) {
            if let Err(refusal) = self.authenticate(head) {
                return refusal_reply(refusal);
            }
            let route = router::parse(line);
            if let Ok(route @ (router::Route::Backtest | router::Route::BacktestExample)) = route {
                return self.backtest(route, head, body);
            }
            let session_root = self.session_root.as_ref().map(SessionRoot::get);
            return v1::dispatch(route, head, self, session_root.as_deref());
        }
        let request_path = line
            .strip_prefix("GET ")
            .and_then(|v| v.strip_suffix(" HTTP/1.1"));
        if let Some(path) = request_path
            && let Some((kind, asset)) = v2_asset(path)
        {
            // Shell assets use stable filenames, so a long max-age would keep
            // serving a previous UI after deployment. Always revalidate with
            // the content ETag instead; a matching browser gets the cheap 304.
            return asset_reply(head, kind, asset, Cow::Borrowed("no-cache"));
        }
        error("404 Not Found", "route_not_found")
    }
}
fn negotiate(mut reply: Response, head: &str, settings: &DashboardSettings) -> Response {
    if reply.kind == "application/json" {
        reply.vary = true;
        if reply.encoding.is_none()
            && reply.body.len() > settings.gzip_min_bytes
            && accepts_gzip(head)
        {
            reply.body = gzip(&reply.body, 1);
            reply.encoding = Some("gzip");
        }
    }
    reply
}
impl Ctx {
    fn backtest(&self, route: router::Route, head: &str, body: &[u8]) -> Response {
        let (view, public_host, settings) = (&self.view, self.public_host(), &self.settings);
        if matches!(route, router::Route::BacktestExample) {
            return response(
                "200 OK",
                "application/json",
                nivra_core::replay::example().to_string(),
            );
        }
        if !view.lock().map(|v| research_available(&v)).unwrap_or(false) {
            return v1::error("409 Conflict", "backtest_paused_for_trading");
        }
        if body.len() > MAX_BODY {
            return v1::error("413 Payload Too Large", "backtest_preview_limit");
        }
        if values(head, "content-type") != ["application/json"] {
            return v1::error("415 Unsupported Media Type", "json_required");
        }
        let origin = values(head, "origin");
        if !origin.is_empty()
            && origin != ["http://127.0.0.1:8771"]
            && public_host.is_none_or(|host| origin != [format!("https://{host}")])
        {
            return v1::error("403 Forbidden", "local_research_origin_required");
        }
        if content_length(head) != Ok(body.len()) {
            return v1::error("400 Bad Request", "invalid_request_length");
        }
        let input: BacktestInput = match serde_json::from_slice(body) {
            Ok(i) => i,
            Err(_) => return v1::error("400 Bad Request", "backtest_request_invalid"),
        };
        let started = Instant::now();
        match nivra_core::replay::evaluate(
            input.manifest.as_bytes(),
            input.events.as_bytes(),
            || started.elapsed() < Duration::from_millis(settings.backtest_timeout_ms.min(3000)),
        ) {
            Ok(report) => match serde_json::to_string(&report) {
                Ok(json) => response("200 OK", "application/json", json),
                Err(_) => v1::error("422 Unprocessable Content", "backtest_report_unavailable"),
            },
            Err(e) => v1::error("422 Unprocessable Content", &e.to_string()),
        }
    }
}
#[cfg(test)]
fn dispatch(
    head: &str,
    body: &[u8],
    token: &str,
    view: &Arc<Mutex<serde_json::Value>>,
    public_host: Option<&str>,
) -> Response {
    let host = public_host.map(|host| DashboardPublicHost::try_from(host.to_owned()).unwrap());
    Ctx::new(
        token.into(),
        host,
        view.clone(),
        DashboardSettings::default(),
    )
    .respond(head, body)
}
fn encode(r: Response) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\n{}X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self'; font-src 'self'; connect-src 'self'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        r.code,
        r.kind,
        r.body.len(),
        r.cache,
        format_args!("{}{}{}{}{}",
            r.etag.as_ref().map(|v| format!("ETag: {v}\r\n")).unwrap_or_default(),
            r.encoding.map(|v| format!("Content-Encoding: {v}\r\n")).unwrap_or_default(),
            match (r.vary,r.cache.starts_with("private")) { (true,true)=>"Vary: Accept-Encoding, Authorization\r\n",(true,false)=>"Vary: Accept-Encoding\r\n",(false,true)=>"Vary: Authorization\r\n",_=>"" },
            r.retry_after.map(|v| format!("Retry-After: {v}\r\n")).unwrap_or_default(),
            r.blob_size.map(|v|format!("X-Blob-Size: {v}\r\n")).unwrap_or_default()),
    ).into_bytes();
    bytes.extend_from_slice(&r.body);
    bytes
}

/// Bind the loopback port and serve until the process exits.
pub fn start(ctx: Ctx) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8771")?;
    let sender = worker_pool(Arc::new(ctx))?;
    thread::Builder::new()
        .name("paper-dashboard".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                enqueue(&sender, stream);
            }
        })?;
    Ok(())
}
/// What every request needs: credentials, limits and the live projections.
#[derive(Clone)]
pub struct Ctx {
    token: String,
    public_host: Option<DashboardPublicHost>,
    view: Arc<Mutex<serde_json::Value>>,
    settings: DashboardSettings,
    session_root: Option<SessionRoot>,
    features: Option<Arc<Mutex<FeatureStore>>>,
    index_features: Option<Arc<Mutex<FeatureStore>>>,
    /// Sealed sessions' sleeve history, read once.
    performance_days: Arc<Mutex<v1::DayCache>>,
    equity: Option<Arc<Mutex<EquitySeries>>>,
    instrument_catalog: Option<Arc<Mutex<Option<crate::instrument_catalog::Catalog>>>>,
    archive: Option<Arc<v1::ArchiveReader>>,
    streams: Arc<AtomicUsize>,
    price_batches: Arc<v1::PriceBatches>,
}
fn worker_pool(ctx: Arc<Ctx>) -> Result<mpsc::SyncSender<TcpStream>> {
    let (sender, receiver) = mpsc::sync_channel::<TcpStream>(ctx.settings.queue);
    let receiver = Arc::new(Mutex::new(receiver));
    for i in 0..ctx.settings.workers {
        let receiver = receiver.clone();
        let ctx = ctx.clone();
        thread::Builder::new()
            .name(format!("paper-dashboard-{i}"))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                loop {
                    let stream = {
                        let Ok(receiver) = receiver.lock() else {
                            return;
                        };
                        receiver.recv()
                    };
                    let Ok(stream) = stream else { return };
                    handle(stream, &ctx);
                }
            })?;
    }
    Ok(sender)
}
fn enqueue(sender: &mpsc::SyncSender<TcpStream>, stream: TcpStream) {
    if let Err(err) = sender.try_send(stream) {
        let (mpsc::TrySendError::Full(mut stream) | mpsc::TrySendError::Disconnected(mut stream)) =
            err;
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut reply = error("503 Service Unavailable", "busy");
        reply.retry_after = Some(1);
        let _ = stream.write_all(&encode(reply));
    }
}
fn handle(mut stream: TcpStream, ctx: &Ctx) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let started = Instant::now();
    let mut bytes = vec![];
    let mut streaming = false;
    let reply = (|| {
        let end = loop {
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).map_err(|_| ())?;
            if n == 0 {
                return Err(());
            }
            bytes.extend_from_slice(&buf[..n]);
            if let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                if pos + 4 > 8192 {
                    return Ok(error("431 Request Header Fields Too Large", "header_limit"));
                }
                break pos + 4;
            }
            if bytes.len() > 8192 || started.elapsed() > Duration::from_secs(5) {
                return Ok(error("431 Request Header Fields Too Large", "header_limit"));
            }
        };
        let head = std::str::from_utf8(&bytes[..end])
            .map_err(|_| ())?
            .to_owned();
        let length = match content_length(&head) {
            Ok(n) => n,
            Err(e) => return Ok(error("400 Bad Request", e)),
        };
        if length > MAX_BODY {
            return Ok(error("413 Payload Too Large", "backtest_preview_limit"));
        }
        // Authenticate before reading any payload: a request with a body, or any
        // POST, costs nothing until its bearer token is checked.
        if (length > 0 || head.starts_with("POST "))
            && let Err(refusal) = ctx.authenticate(&head)
        {
            return Ok(refusal_reply(refusal));
        }
        while bytes.len() < end + length {
            if started.elapsed() > Duration::from_secs(5) {
                return Ok(error("408 Request Timeout", "request_deadline"));
            }
            let mut buf = [0; 8192];
            let n = stream.read(&mut buf).map_err(|_| ())?;
            if n == 0 {
                return Err(());
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        if bytes.len() != end + length {
            return Ok(error("400 Bad Request", "invalid_request_length"));
        }
        if v1::wants_sse(&head) {
            match stream.try_clone() {
                Ok(stream) => match v1::start_sse(stream, &head, ctx.clone()) {
                    Ok(()) => {
                        streaming = true;
                        return Ok(response("200 OK", "text/event-stream", b""));
                    }
                    Err((code, reason, retry_after)) => {
                        let mut reply = v1::error(code, reason);
                        reply.retry_after = retry_after;
                        return Ok(reply);
                    }
                },
                Err(_) => return Ok(v1::error("503 Service Unavailable", "stream_unavailable")),
            }
        }
        if matches!(
            router::parse(head.lines().next().unwrap_or_default()),
            Ok(router::Route::Events(_))
        ) {
            return Ok(v1::poll_events(&head, ctx));
        }
        Ok(ctx.respond(&head, &bytes[end..]))
    })()
    .unwrap_or_else(|(): ()| error("400 Bad Request", "request_unavailable"));
    if !streaming {
        let _ = stream.write_all(&encode(reply));
    }
}

#[cfg(test)]
mod e2e_tests;
