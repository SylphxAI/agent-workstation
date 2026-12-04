//! Full-desktop takeover over an authenticated binary WebSocket.
//!
//! Input and UTF-8 clipboard commits are scoped to one human control cycle.
//! Frame delivery is driven by Wayland damage and receiver acknowledgments.
//!
//! The page can be served two ways, together or alone: on its own listener
//! ([`TakeoverConfig::bind`]), and mounted in the caller's HTTP server under
//! any path prefix ([`Takeover::router`]). Where people reach it is the
//! public URL, which may change while the session runs
//! ([`Takeover::set_public_url`]); the page accepts requests from that
//! origin and scopes its cookie to that path.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
#[cfg(target_os = "linux")]
use axum::extract::DefaultBodyLimit;
#[cfg(target_os = "linux")]
use axum::extract::ws::Message;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use chrono::{DateTime, Utc};
#[cfg(target_os = "linux")]
use futures::FutureExt;
use futures::Stream;
#[cfg(target_os = "linux")]
use futures::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use url::Url;

use crate::error::{Error, Result};
use crate::gate::{ControlGate, Holder};
use crate::telemetry::{self, Traceparent};

/// Longest hand-back note accepted, in characters.
pub const MAX_NOTE_CHARS: usize = 2000;
/// Where and how the takeover server listens.
#[derive(Clone)]
pub struct TakeoverConfig {
    /// Own listener; defaults to `127.0.0.1:0`. `None` serves the page only
    /// through [`Takeover::router`], which then needs a `public_url`.
    pub bind: Option<SocketAddr>,
    /// URL people reach the page at (a reverse proxy, a tunnel, or the
    /// caller's own server where it mounts [`Takeover::router`]); defaults
    /// to `http://<local_addr>/`. Settable later with
    /// [`Takeover::set_public_url`].
    pub public_url: Option<Url>,
    /// Session token; `None` draws 32 random bytes (URL-safe base64).
    pub token: Option<String>,
}

impl Default for TakeoverConfig {
    fn default() -> Self {
        Self {
            bind: Some(SocketAddr::from(([127, 0, 0, 1], 0))),
            public_url: None,
            token: None,
        }
    }
}

impl std::fmt::Debug for TakeoverConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TakeoverConfig")
            .field("bind", &self.bind)
            .field("public_url", &self.public_url.as_ref().map(Url::as_str))
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Which page the person receives when taking control.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TakeoverTarget {
    /// Keep the browser's current desktop and tabs unchanged.
    #[default]
    Current,
    /// Navigate a new tab directly, with no inherited tab DOM, history or
    /// prior input. Uses the same profile: cookies and origin storage are shared.
    CleanTab {
        /// An HTTP(S) URL without embedded credentials, or about:blank.
        url: String,
    },
}

impl TakeoverTarget {
    pub(crate) fn url(&self) -> Result<Option<&str>> {
        let Self::CleanTab { url } = self else {
            return Ok(None);
        };
        if url == "about:blank" {
            return Ok(Some(url));
        }
        let parsed =
            Url::parse(url).map_err(|_| Error::InvalidInput("invalid clean-tab URL".into()))?;
        if matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
            && parsed.username().is_empty()
            && parsed.password().is_none()
        {
            return Ok(Some(url));
        }
        Err(Error::InvalidInput(
            "clean-tab URL must be HTTP(S) without credentials, or about:blank".into(),
        ))
    }
}

/// Current human-takeover status of a session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TakeoverStatus {
    /// Current control holder: `"agent"` or `"human"`.
    pub holder: String,
    /// Token-authenticated takeover URL, when takeover is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover_url: Option<String>,
    /// When the human took control, if `"human"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<DateTime<Utc>>,
    /// Caller-supplied principal label for the human holder, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// Configured human idle expiry in milliseconds (`None` = explicit hand-back only).
    pub idle_timeout_ms: Option<u64>,
    /// Remaining human idle time in milliseconds while `"human"`.
    pub idle_remaining_ms: Option<u64>,
    /// Whether the session's browser process is currently running.
    pub browser_running: bool,
}

impl TakeoverStatus {
    /// Build status from a session's [`ControlGate`], optional takeover URL, and browser liveness.
    pub fn from_gate(
        gate: &ControlGate,
        takeover_url: Option<String>,
        browser_running: bool,
    ) -> Self {
        let millis = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        let timeout = gate.human_idle_timeout();
        match gate.holder() {
            Holder::Agent => Self {
                holder: "agent".into(),
                takeover_url,
                since: None,
                principal: None,
                idle_timeout_ms: timeout.map(millis),
                idle_remaining_ms: None,
                browser_running,
            },
            Holder::Human {
                since,
                principal,
                last_input,
            } => {
                let idle = (Utc::now() - last_input).to_std().unwrap_or_default();
                let remaining = timeout.map(|t| millis(t.saturating_sub(idle)));
                Self {
                    holder: "human".into(),
                    takeover_url,
                    since: Some(since),
                    principal,
                    idle_timeout_ms: timeout.map(millis),
                    idle_remaining_ms: remaining,
                    browser_running,
                }
            }
        }
    }
}

/// Hint for a viewer's virtual keyboard layout. Never contains field text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputPurpose {
    /// Default keyboard.
    #[default]
    Text,
    /// Email address.
    Email,
    /// Web address.
    Url,
    /// Search query.
    Search,
    /// Decimal number.
    Decimal,
}

/// Geometry and focus only; no field names, contents or text selection.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputContext {
    /// An editable control currently has remote keyboard focus.
    pub active: bool,
    /// Keyboard layout hint for the focused control.
    pub purpose: InputPurpose,
    /// Visible editable bounds as `[x, y, width, height]` in framebuffer pixels.
    pub rects: Vec<[i32; 4]>,
}

/// Optional read-only snapshot provider. A missing or timed-out result becomes
/// an empty snapshot. Futures can be dropped on hand-back or disconnect; do
/// not spawn detached work here.
pub type InputContextSource =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, Option<InputContext>> + Send + Sync>;

pub(crate) const MAX_EDITABLE_RECTS: usize = 128;
const INPUT_DEBOUNCE: Duration = Duration::from_millis(180);
const INPUT_POLL: Duration = Duration::from_millis(800);
const INPUT_TIMEOUT: Duration = Duration::from_millis(500);

/// A running takeover server. Dropping it stops the server too.
pub struct Takeover {
    addr: Option<SocketAddr>,
    shared: Arc<Shared>,
    app: Router,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Takeover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Takeover")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

/// Where people reach the page.
struct Public {
    base: Url,
    origin: Option<String>,
}

impl Public {
    fn new(mut base: Url) -> Result<Self> {
        if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
            return Err(Error::InvalidInput(format!(
                "takeover public URL {base} must be http(s) with a host"
            )));
        }
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        base.set_query(None);
        base.set_fragment(None);
        let origin = Some(base.origin().ascii_serialization()).filter(|o| o != "null");
        Ok(Self { base, origin })
    }
}

struct Shared {
    token: String,
    parent: Option<Traceparent>,
    cookie: String,
    public: std::sync::RwLock<Public>,
    browser_exited: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "linux")]
    wayland: PathBuf,
    gate: Arc<ControlGate>,
    stop: watch::Receiver<bool>,
    input_context: Option<InputContextSource>,
    input_activity: watch::Sender<Option<Instant>>,
    // Serialize revocation with control changes from already admitted requests.
    control: std::sync::Mutex<()>,
}

impl Shared {
    fn note_input_activity(&self) {
        if self.input_activity.receiver_count() != 0 {
            self.input_activity.send_replace(Some(Instant::now()));
        }
    }

    fn is_stopped(&self) -> bool {
        *self.stop.borrow() || self.stop.has_changed().is_err()
    }

    fn public(&self) -> std::sync::RwLockReadGuard<'_, Public> {
        self.public.read().unwrap_or_else(|p| p.into_inner())
    }
}

impl Takeover {
    /// Bind and serve the page and bridge for the display at `wayland`.
    pub async fn start(
        config: TakeoverConfig,
        wayland: PathBuf,
        gate: Arc<ControlGate>,
    ) -> Result<Takeover> {
        Self::start_with_liveness(config, wayland, gate, Arc::default(), None).await
    }

    /// Start with editable target and focus metadata on the authenticated
    /// events stream. The provider is only called while a human viewer holds
    /// control; a viewer joining mid-cycle gets its own initial snapshot.
    pub async fn start_with_input_context(
        config: TakeoverConfig,
        wayland: PathBuf,
        gate: Arc<ControlGate>,
        source: InputContextSource,
    ) -> Result<Takeover> {
        Self::start_with_liveness(config, wayland, gate, Arc::default(), Some(source)).await
    }

    pub(crate) async fn start_with_liveness(
        config: TakeoverConfig,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] wayland: PathBuf,
        gate: Arc<ControlGate>,
        browser_exited: Arc<std::sync::atomic::AtomicBool>,
        input_context: Option<InputContextSource>,
    ) -> Result<Takeover> {
        let token = match config.token {
            Some(t) if t.is_empty() => {
                return Err(Error::InvalidInput("empty takeover token".into()));
            }
            Some(t) => t,
            None => random_token()?,
        };
        let listener = match config.bind {
            Some(bind) => Some(TcpListener::bind(bind).await?),
            None => None,
        };
        let addr = listener.as_ref().map(TcpListener::local_addr).transpose()?;
        let base = match (config.public_url, addr) {
            (Some(u), _) => u,
            (None, Some(addr)) => Url::parse(&format!("http://{addr}/"))
                .map_err(|e| Error::InvalidInput(e.to_string()))?,
            (None, None) => {
                return Err(Error::InvalidInput(
                    "a takeover without its own listener needs a public URL".into(),
                ));
            }
        };
        let (stop, mut stop_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            token,
            parent: Traceparent::current(),
            cookie: format!("awt{}", &random_token()?[..8]),
            public: std::sync::RwLock::new(Public::new(base)?),
            browser_exited,
            #[cfg(target_os = "linux")]
            wayland,
            gate,
            stop: stop_rx.clone(),
            input_context,
            input_activity: watch::channel(None).0,
            control: std::sync::Mutex::new(()),
        });
        let app = Router::new()
            .route("/", get(page))
            .route("/ws", get(ws))
            .route("/state", get(state))
            .route("/events", get(events))
            .route("/take", post(take))
            .route("/release", post(release))
            .route("/{*path}", get(asset));
        #[cfg(target_os = "linux")]
        let app = app.route(
            "/clipboard",
            get(clipboard_events)
                .post(paste)
                .layer(DefaultBodyLimit::max(crate::wayland::MAX_CLIPBOARD)),
        );
        let app = app
            .layer(middleware::from_fn_with_state(shared.clone(), guard))
            .with_state(shared.clone());
        let task = listener.map(|listener| {
            let app = app.clone();
            let parent = shared.parent;
            tokio::spawn(async move {
                let shutdown = async move { stopped(&mut stop_rx).await };
                if let Err(e) = axum::serve(listener, app)
                    .with_graceful_shutdown(shutdown)
                    .await
                {
                    Traceparent::scope(parent, async {
                        telemetry::fault("takeover_server", &e.into());
                    })
                    .await;
                }
            })
        });
        Ok(Takeover {
            addr,
            shared,
            app,
            stop,
            task,
        })
    }

    /// Page URL as people reach it, including the token.
    pub fn url(&self) -> Url {
        let mut url = self.shared.public().base.clone();
        url.query_pairs_mut()
            .clear()
            .append_pair("token", &self.shared.token);
        url
    }

    /// Change where people reach the page (a tunnel that started after the
    /// session, or the caller's mount point). Requests from the new origin
    /// are accepted from now on; the old origin's are refused unless it is
    /// the same host the request names.
    pub fn set_public_url(&self, url: Url) -> Result<()> {
        let public = Public::new(url)?;
        *self
            .shared
            .public
            .write()
            .unwrap_or_else(|p| p.into_inner()) = public;
        Ok(())
    }

    /// The page and its endpoints as a router, for mounting in the caller's
    /// own HTTP server under the public URL's path (for example with
    /// `Router::nest_service`). Every request still needs the token.
    pub fn router(&self) -> Router {
        self.app.clone()
    }

    /// Own listener's address, when it has one.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    /// Stop serving and close every bridge and event stream; a mounted
    /// router answers `410 Gone` from then on. The own listener's task ends
    /// on its own.
    pub fn stop(&self) {
        let _control = self
            .shared
            .control
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _ = self.stop.send(true);
    }

    /// [`Takeover::stop`], then wait for the own listener's task to end.
    pub async fn shutdown(self) {
        self.stop();
        if let Some(task) = self.task {
            let _ = task.await;
        }
    }
}

/// Resolves once [`Takeover::shutdown`] is called or the [`Takeover`] is dropped.
async fn stopped(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await;
}

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Every token the request presents, from any accepted place.
fn presented(headers: &HeaderMap, uri: &Uri, cookie: &str) -> Vec<String> {
    let mut found = Vec::new();
    if let Some(q) = uri.query() {
        found.extend(
            url::form_urlencoded::parse(q.as_bytes())
                .filter(|(k, _)| k == "token")
                .map(|(_, v)| v.into_owned()),
        );
    }
    let header = |name| {
        headers
            .get_all(name)
            .into_iter()
            .filter_map(|v| v.to_str().ok())
    };
    found.extend(
        header(header::AUTHORIZATION)
            .filter_map(|v| v.strip_prefix("Bearer "))
            .map(str::to_owned),
    );
    for pair in header(header::COOKIE).flat_map(|v| v.split(';')) {
        if let Some((_, v)) = pair.trim().split_once('=').filter(|(k, _)| *k == cookie) {
            found.push(v.to_owned());
        }
    }
    found
}

fn reject(status: StatusCode, msg: &str) -> Response {
    (
        status,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        msg.to_owned(),
    )
        .into_response()
}

async fn guard(State(s): State<Arc<Shared>>, req: Request, next: Next) -> Response {
    if s.is_stopped() {
        return StatusCode::GONE.into_response();
    }
    let tokens = presented(req.headers(), req.uri(), &s.cookie);
    if tokens.is_empty() {
        return reject(StatusCode::UNAUTHORIZED, "token required");
    }
    if !tokens
        .iter()
        .any(|t| ct_eq(t.as_bytes(), s.token.as_bytes()))
    {
        return reject(StatusCode::FORBIDDEN, "wrong token");
    }
    // A browser on another origin (another local port shares cookies) may not drive this one.
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .map(|o| o.to_str().unwrap_or("null"))
    {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok());
        let same_host = origin.split_once("://").map(|(_, rest)| rest) == host;
        if !same_host && s.public().origin.as_deref() != Some(origin) {
            return reject(StatusCode::FORBIDDEN, "cross-origin request");
        }
    }
    let mut stop = s.stop.clone();
    let mut res = tokio::select! {
        biased;
        _ = stopped(&mut stop) => return StatusCode::GONE.into_response(),
        res = next.run(req) => res,
    };
    let h = res.headers_mut();
    for (k, v) in [
        ("cache-control", "no-store"),
        ("referrer-policy", "no-referrer"),
        ("x-content-type-options", "nosniff"),
        (
            "content-security-policy",
            "default-src 'self'; img-src 'self' data: blob:; connect-src 'self'; frame-ancestors 'none'",
        ),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    res
}

macro_rules! assets {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/takeover/", $path)) as &[u8])),*]
    };
}

static ASSETS: &[(&str, &[u8])] = assets! {
    "index.html", "app.js", "app.css", "input.js", "viewport.js", "stream.js", "raster.js"
};

fn serve_asset(path: &str) -> Response {
    let Some((_, body)) = ASSETS.iter().find(|(p, _)| *p == path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let kind = match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    };
    ([(header::CONTENT_TYPE, kind)], Body::from(*body)).into_response()
}

async fn page(State(s): State<Arc<Shared>>) -> Response {
    let mut res = serve_asset("index.html");
    let cookie = {
        let public = s.public();
        let secure = if public.base.scheme() == "https" {
            "; Secure"
        } else {
            ""
        };
        format!(
            "{}={}; Path={}; HttpOnly; SameSite=Strict{secure}",
            s.cookie,
            s.token,
            public.base.path()
        )
    };
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

async fn asset(uri: Uri) -> Response {
    serve_asset(uri.path().trim_start_matches('/'))
}

/// The holder as JSON, plus a key that changes whenever a client should hear.
fn snapshot(shared: &Shared) -> (serde_json::Value, String, Option<DateTime<Utc>>) {
    let gate = &shared.gate;
    let running = !shared
        .browser_exited
        .load(std::sync::atomic::Ordering::Acquire);
    let (mut json, key, since) = match gate.holder() {
        Holder::Agent => (
            serde_json::json!({ "holder": "agent" }),
            "agent".into(),
            None,
        ),
        Holder::Human {
            since,
            principal,
            last_input,
        } => {
            let idle = (Utc::now() - last_input).to_std().unwrap_or_default();
            let timeout = gate.human_idle_timeout();
            let millis = |d: std::time::Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
            let remaining = timeout.map(|t| millis(t.saturating_sub(idle)));
            let json = serde_json::json!({
                "holder": "human", "since": since, "principal": principal,
                "idle_timeout_ms": timeout.map(millis), "idle_remaining_ms": remaining,
            });
            (json, format!("human {since} {last_input}"), Some(since))
        }
    };
    json["browser_running"] = running.into();
    (json, format!("{key} browser={running}"), since)
}

async fn state(State(s): State<Arc<Shared>>) -> Json<serde_json::Value> {
    Json(snapshot(&s).0)
}

async fn take(State(s): State<Arc<Shared>>) -> Response {
    let result = s
        .gate
        .take_with(None, None, || {
            let control = s.control.lock().unwrap_or_else(|p| p.into_inner());
            (!s.is_stopped()).then_some(control)
        })
        .await;
    if let Err(error) = result {
        return match error {
            Error::Closed => StatusCode::GONE,
            error => {
                telemetry::fault("takeover_prepare", &error);
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
        .into_response();
    }
    s.note_input_activity();
    Json(snapshot(&s).0).into_response()
}

async fn release(State(s): State<Arc<Shared>>, body: Bytes) -> Response {
    #[derive(serde::Deserialize)]
    struct Body {
        note: Option<String>,
    }
    let note = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Body>(&body) {
            Ok(b) => b
                .note
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty()),
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        }
    };
    if note
        .as_ref()
        .is_some_and(|n| n.chars().count() > MAX_NOTE_CHARS)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("note exceeds {MAX_NOTE_CHARS} characters"),
        )
            .into_response();
    }
    let _control = s.control.lock().unwrap_or_else(|p| p.into_inner());
    if s.is_stopped() {
        return StatusCode::GONE.into_response();
    }
    s.gate.release(note);
    Json(snapshot(&s).0).into_response()
}

// Keep probe state in the response body; dropping the viewer cancels its work.
struct ViewerEvents {
    shared: Arc<Shared>,
    holder: watch::Receiver<Holder>,
    stop: watch::Receiver<bool>,
    activity: Option<watch::Receiver<Option<Instant>>>,
    last_state: Option<String>,
    last_input: Option<InputContext>,
    since: Option<DateTime<Utc>>,
    next_state: Instant,
    next_input: Instant,
    debounce_at: Option<Instant>,
}

impl ViewerEvents {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            holder: shared.gate.subscribe(),
            stop: shared.stop.clone(),
            shared,
            last_state: None,
            last_input: None,
            since: None,
            activity: None,
            next_state: Instant::now(),
            next_input: Instant::now(),
            debounce_at: None,
        }
    }

    async fn next(&mut self) -> Option<Event> {
        loop {
            let s = &self.shared;
            if s.is_stopped() {
                return None;
            }
            let now = Instant::now();
            if now >= self.next_state || self.holder.has_changed().ok()? {
                self.holder.borrow_and_update();
                // snapshot() also drives idle expiry. The same snapshot is the
                // authority for both the state event and its input cycle.
                let (data, key, since) = snapshot(s);
                if since != self.since {
                    self.since = since;
                    self.activity = (since.is_some() && s.input_context.is_some())
                        .then(|| s.input_activity.subscribe());
                    self.last_input = None;
                    self.next_input = now;
                    self.debounce_at = None;
                }
                self.next_state = now + Duration::from_secs(1);
                if self.last_state.as_ref() != Some(&key) {
                    self.last_state = Some(key);
                    return Some(Event::default().event("state").data(data.to_string()));
                }
            }

            let mut wake = self.next_state;
            if let (Some(since), Some(activity), Some(source)) =
                (self.since, &mut self.activity, &s.input_context)
            {
                if activity.has_changed().ok()? {
                    self.debounce_at = activity.borrow_and_update().map(|at| at + INPUT_DEBOUNCE);
                }
                let due = self
                    .debounce_at
                    .map_or(self.next_input, |at| at.min(self.next_input));
                if now >= due {
                    if s.gate.with_human_control(since, false, || Ok(())).is_err() {
                        self.next_state = now;
                        continue;
                    }
                    let mut context = tokio::select! {
                        biased;
                        _ = stopped(&mut self.stop) => return None,
                        _ = self.holder.changed() => { self.next_state = now; continue; }
                        r = tokio::time::timeout(INPUT_TIMEOUT, async { source().await }) =>
                            r.ok().flatten().unwrap_or_default(),
                    };
                    self.next_input = Instant::now() + INPUT_POLL;
                    self.debounce_at = None;
                    context.rects.retain(|[_, _, w, h]| *w > 0 && *h > 0);
                    context.rects.truncate(MAX_EDITABLE_RECTS);
                    if !context.active {
                        context.purpose = InputPurpose::Text;
                    }
                    if self.last_input.as_ref() != Some(&context) {
                        let event = Event::default()
                            .event("input")
                            .json_data(InputUpdate {
                                since,
                                context: &context,
                            })
                            .expect("serializable input metadata");
                        let _control = s.control.lock().unwrap_or_else(|p| p.into_inner());
                        if !s.is_stopped()
                            && s.gate.with_human_control(since, false, || Ok(())).is_ok()
                        {
                            self.last_input = Some(context);
                            return Some(event);
                        }
                    }
                    continue;
                }
                wake = wake.min(due);
            }
            tokio::select! {
                biased;
                _ = stopped(&mut self.stop) => return None,
                r = self.holder.changed() => { r.ok()?; self.next_state = now; }
                _ = async {
                    if let Some(activity) = &mut self.activity {
                        if activity.changed().await.is_ok() {
                            self.debounce_at = activity.borrow_and_update().map(|at| at + INPUT_DEBOUNCE);
                        }
                    } else {
                        std::future::pending().await
                    }
                } => {}
                _ = tokio::time::sleep_until(wake) => {}
            }
        }
    }
}

#[derive(serde::Serialize)]
struct InputUpdate<'a> {
    since: DateTime<Utc>,
    #[serde(flatten)]
    context: &'a InputContext,
}

async fn events(
    State(s): State<Arc<Shared>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = futures::stream::unfold(ViewerEvents::new(s), |mut state| async move {
        state.next().await.map(|event| (Ok(event), state))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(target_os = "linux")]
fn clipboard_cycle(s: &Shared, uri: &Uri) -> std::result::Result<DateTime<Utc>, StatusCode> {
    let since = uri
        .query()
        .and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes()).find_map(|(key, value)| {
                if key == "since" {
                    value.parse().ok()
                } else {
                    None
                }
            })
        })
        .ok_or(StatusCode::BAD_REQUEST)?;
    s.gate
        .with_human_control(since, false, || Ok(()))
        .map_err(|_| StatusCode::CONFLICT)?;
    Ok(since)
}

#[cfg(target_os = "linux")]
async fn paste(State(s): State<Arc<Shared>>, uri: Uri, body: Bytes) -> StatusCode {
    let socket = s.wayland.clone();
    let since = match clipboard_cycle(&s, &uri) {
        Ok(since) => since,
        Err(status) => return status,
    };
    let Ok(text) = std::str::from_utf8(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if text.is_empty() {
        return StatusCode::NO_CONTENT;
    }
    let text = text.to_owned();
    match tokio::task::spawn_blocking(move || {
        crate::wayland::paste_clipboard(&socket, text, |commit| {
            let _control = s.control.lock().unwrap_or_else(|p| p.into_inner());
            if s.is_stopped() {
                return Err(Error::Closed);
            }
            s.gate.with_human_control(since, true, commit)
        })
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        Ok(Err(Error::Refused(_))) => StatusCode::CONFLICT,
        Ok(Err(Error::Closed)) => StatusCode::GONE,
        _ => StatusCode::BAD_GATEWAY,
    }
}

#[cfg(target_os = "linux")]
async fn clipboard_events(State(s): State<Arc<Shared>>, uri: Uri) -> Response {
    let socket = s.wayland.clone();
    let since = match clipboard_cycle(&s, &uri) {
        Ok(since) => since,
        Err(status) => return status.into_response(),
    };
    let mut stop = s.stop.clone();
    let mut holder = s.gate.subscribe();
    let revoked = async move {
        let handback = async move {
            let _ = holder
                .wait_for(
                    |h| !matches!(h, Holder::Human { since: current, .. } if *current == since),
                )
                .await;
        };
        tokio::select! { _ = stopped(&mut stop) => {}, _ = handback => {} }
    }
    .shared();
    let changes = tokio::select! {
        biased;
        _ = revoked.clone() => return StatusCode::CONFLICT.into_response(),
        r = crate::wayland::ClipboardChanges::open(socket) => match r {
            Ok(changes) => changes,
            Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
        },
    };
    let stream = futures::stream::unfold(
        (changes, revoked, s, true),
        move |(mut changes, revoked, s, baseline)| async move {
            let text = tokio::select! {
                biased;
                _ = revoked.clone() => return None,
                result = changes.next() => result.ok()?,
            };
            let data = serde_json::to_string(&text).expect("serializable clipboard text");
            let event = Event::default()
                .event(if baseline { "baseline" } else { "clipboard" })
                .data(data);
            {
                let _control = s.control.lock().unwrap_or_else(|p| p.into_inner());
                if s.is_stopped() {
                    return None;
                }
                s.gate.with_human_control(since, false, || Ok(())).ok()?;
            }
            Some((Ok::<_, Infallible>(event), (changes, revoked, s, false)))
        },
    );
    (
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

async fn ws(State(s): State<Arc<Shared>>, up: WebSocketUpgrade) -> Response {
    up.protocols(["waystream.v1"])
        .max_message_size(1024)
        .max_frame_size(1024)
        .on_upgrade(move |socket| Traceparent::scope(s.parent, bridge(socket, s)))
}

#[cfg(target_os = "linux")]
async fn bridge(socket: WebSocket, s: Arc<Shared>) {
    let mut stop = s.stop.clone();
    let mut event = telemetry::Event::new("takeover_session");
    let result = Traceparent::scope(event.context().or(s.parent), async {
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => Ok(()),
            result = bridge_until_disconnected(socket, &s) => result,
        }
    })
    .await;
    if result.is_err() {
        event.mark("stream_closed_with_error");
    }
    event.finish(&result, telemetry::Metrics::default());
}

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ViewerMessage {
    Pointer {
        since: DateTime<Utc>,
        x: u32,
        y: u32,
        mask: u16,
    },
    Key {
        since: DateTime<Utc>,
        name: String,
        down: bool,
    },
    Reset {
        since: DateTime<Utc>,
    },
}

#[cfg(target_os = "linux")]
async fn bridge_until_disconnected(socket: WebSocket, s: &Shared) -> Result<()> {
    use crate::waystream::stream::{Update, produce};
    use std::collections::VecDeque;
    use tokio::sync::{Semaphore, mpsc};

    // Four ordered frames cover RTT at 60 Hz without an unbounded queue. TCP
    // controls network congestion; these credits cover end-to-end rendering.
    const WINDOW: usize = 4;
    let (updates, mut rx) = mpsc::channel::<Update>(WINDOW);
    let credits = Arc::new(Semaphore::new(WINDOW));
    let feed = produce(s.wayland.clone(), credits, updates);
    let interval = std::time::Duration::from_secs(30);
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut summary = telemetry::Event::new("waystream_interval");
    let mut frames = 0u64;
    let mut drops = 0u64;
    tokio::pin!(feed);
    let (mut output, mut input) = socket.split();
    let mut outstanding = VecDeque::new();
    let mut next = 0u32;
    let mut size = (0, 0);
    let mut holder = s.gate.subscribe();
    let mut cycle = None;
    let mut device: Option<crate::wayland::ViewerInput> = None;
    loop {
        let ack_deadline = outstanding
            .front()
            .map(|(_, _, sent): &(u32, _, Instant)| *sent + Duration::from_secs(30));
        let wait_for_ack_deadline = async {
            match ack_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = wait_for_ack_deadline => {
                // The viewer's built-in reconnect starts with fresh credit and
                // a full keyframe; do not skip a frame on this ordered socket.
                let error = Err(Error::Timeout("viewer frame acknowledgement".into()));
                summary.mark("viewer_ack_deadline");
                summary.complete("terminal_failure", Some("waystream_ack_timeout"), Some("reconnect_viewer"), telemetry::Metrics {
                    frames: Some(frames), frame_drops: Some(outstanding.len() as u64), ..Default::default()
                });
                return error;
            },
            outcome = &mut feed => {
                summary.finish(&outcome, telemetry::Metrics { frames: Some(frames), frame_drops: Some(drops), ..Default::default() });
                return outcome;
            },
            _ = tick.tick() => {
                summary.complete("ok", None, None, telemetry::Metrics { frames: Some(frames), frame_drops: Some(drops), ..Default::default() });
                summary = telemetry::Event::new("waystream_interval");
                frames = 0;
                drops = 0;
            },
            changed = holder.changed() => {
                if changed.is_err() { return Ok(()); }
                let same = matches!(*holder.borrow_and_update(), Holder::Human { since, .. } if Some(since) == cycle);
                if !same { device = None; cycle = None; }
            },
            update = rx.recv() => {
                let Some(update) = update else { return (&mut feed).await; };
                size = (update.width, update.height);
                drops += update.recovery_drops;
                let mut payload = Vec::with_capacity(update.payload.len() + 4);
                payload.extend_from_slice(&next.to_le_bytes());
                payload.extend_from_slice(&update.payload);
                match tokio::time::timeout(std::time::Duration::from_secs(10), output.send(Message::Binary(payload.into()))).await {
                    Ok(Ok(())) => frames += 1,
                    Ok(Err(_)) | Err(_) => {
                        drops += 1;
                        let error = Err(Error::Process("viewer frame send failed".into()));
                        summary.finish(&error, telemetry::Metrics { frames: Some(frames), frame_drops: Some(drops), ..Default::default() });
                        return error;
                    }
                }
                outstanding.push_back((next, update.credit, Instant::now()));
                next = next.wrapping_add(1);
            },
            message = input.next() => match message {
                Some(Ok(Message::Binary(ack))) if ack.len() == 4 => {
                    let seq = u32::from_le_bytes(ack.as_ref().try_into().expect("checked size"));
                    if !outstanding.front().is_some_and(|(first, _, _)| *first == seq) { return Err(Error::protocol("unexpected viewer acknowledgement")); }
                    outstanding.pop_front();
                },
                Some(Ok(Message::Text(text))) => {
                    let Ok(event) = serde_json::from_str::<ViewerMessage>(&text) else { return Err(Error::protocol("invalid viewer input message")); };
                    let since = match &event {
                        ViewerMessage::Pointer { since, x, y, mask } if *x < size.0 && *y < size.1 && *mask < 512 => *since,
                        ViewerMessage::Key { since, name, .. } if !name.is_empty() && name.len() <= 32 && !name.chars().any(char::is_control) => *since,
                        ViewerMessage::Reset { since } => *since,
                        _ => continue,
                    };
                    if s.gate.with_human_control(since, false, || Ok(())).is_err() { continue; }
                    if cycle != Some(since) { device = None; cycle = Some(since); }
                    if matches!(event, ViewerMessage::Reset { .. }) { device = None; continue; }
                    if device.is_none() {
                        let path = s.wayland.clone();
                        device = Some(tokio::task::spawn_blocking(move || crate::wayland::ViewerInput::open(&path))
                            .await.map_err(|e| Error::Process(format!("viewer seat: {e}")))??);
                    }
                    let d = device.as_mut().expect("input device opened");
                    let commit = {
                        let _shutdown = s.control.lock().unwrap_or_else(|p| p.into_inner());
                        if s.is_stopped() { return Ok(()); }
                        s.gate.with_human_control(since, true, || match event {
                            ViewerMessage::Pointer { x, y, mask, .. } => {
                                d.pointer(x, y, mask, size)?;
                                s.gate.note_pointer(f64::from(x), f64::from(y));
                                Ok(())
                            },
                            ViewerMessage::Key { name, down, .. } => d.key(&name, down),
                            ViewerMessage::Reset { .. } => Ok(()),
                        })
                    };
                    match commit {
                        Ok(()) => s.note_input_activity(),
                        Err(error) => {
                            if !matches!(error, Error::HumanInControl { .. } | Error::Refused(_)) {
                                telemetry::fault("wayland_viewer_input", &error);
                            }
                            device = None;
                        }
                    }
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                Some(Err(_)) => return Err(Error::protocol("viewer socket read failed")),
                _ => {
                    summary.complete("ok", None, None, telemetry::Metrics { frames: Some(frames), frame_drops: Some(drops), ..Default::default() });
                    return Ok(());
                },
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn bridge(socket: WebSocket, _s: Arc<Shared>) {
    drop(socket);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn editable_events_are_authenticated_cycle_scoped_bounded_and_deduplicated() {
        use http_body_util::BodyExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tower::ServiceExt as _;

        let gate = ControlGate::with_human_idle_timeout(None);
        let calls = Arc::new(AtomicUsize::new(0));
        let source: InputContextSource = {
            let calls = calls.clone();
            Arc::new(move || {
                let call = calls.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    match call {
                        0 | 1 => Some(InputContext {
                            active: true,
                            purpose: InputPurpose::Email,
                            rects: [[0, 0, 0, 1]]
                                .into_iter()
                                .chain((0..200).map(|x| [x, 12, 22, 32]))
                                .collect(),
                        }),
                        2 => None,
                        _ => std::future::pending().await,
                    }
                })
            })
        };
        let takeover = Takeover::start_with_input_context(
            TakeoverConfig {
                bind: None,
                public_url: Some(Url::parse("https://desk.example/").unwrap()),
                token: Some("test-token".into()),
            },
            PathBuf::from("unused.sock"),
            gate.clone(),
            source,
        )
        .await
        .unwrap();
        let request = |path, method| {
            takeover.router().oneshot(
                Request::builder()
                    .uri(path)
                    .method(method)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let take = || request("/take?token=test-token", "POST");
        let release = || request("/release?token=test-token", "POST");
        assert_eq!(
            request("/events", "GET").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(take().await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            request("/events?token=wrong", "GET")
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(calls.load(Ordering::Relaxed), 0, "no authenticated viewer");
        assert_eq!(release().await.unwrap().status(), StatusCode::OK);

        let response = request("/events?token=test-token", "GET").await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        assert_eq!(event_data(&mut body, "state").await["holder"], "agent");
        assert!(futures::poll!(Box::pin(body.frame())).is_pending());
        assert_eq!(calls.load(Ordering::Relaxed), 0, "agent holds control");

        assert_eq!(take().await.unwrap().status(), StatusCode::OK);
        let human = event_data(&mut body, "state").await;
        assert_eq!(human["holder"], "human");
        let input = event_data(&mut body, "input").await;
        assert_eq!(input["since"], human["since"]);
        assert_eq!(input["active"], true);
        assert_eq!(input["purpose"], "email");
        assert_eq!(input["rects"].as_array().unwrap().len(), MAX_EDITABLE_RECTS);
        assert_eq!(input["rects"][0], serde_json::json!([0, 12, 22, 32]));
        assert_eq!(
            input.as_object().unwrap().len(),
            4,
            "geometry/focus/cycle only"
        );

        takeover.shared.note_input_activity();
        assert!(futures::poll!(Box::pin(body.frame())).is_pending());
        tokio::time::advance(INPUT_DEBOUNCE).await;
        assert!(
            futures::poll!(Box::pin(body.frame())).is_pending(),
            "unchanged input must not stream again"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        let empty = event_data(&mut body, "input").await;
        assert_eq!(
            empty,
            serde_json::json!({
                "since": human["since"], "active": false, "purpose": "text", "rects": []
            })
        );
        assert_eq!(calls.load(Ordering::Relaxed), 3);

        // Hand-back while a provider is suspended cancels it and emits no input.
        tokio::time::advance(INPUT_POLL).await;
        assert!(futures::poll!(Box::pin(body.frame())).is_pending());
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        assert_eq!(release().await.unwrap().status(), StatusCode::OK);
        assert_eq!(event_data(&mut body, "state").await["holder"], "agent");
        assert!(futures::poll!(Box::pin(body.frame())).is_pending());
        assert_eq!(calls.load(Ordering::Relaxed), 4);

        // A new cycle receives a baseline even when the source times out.
        assert_eq!(take().await.unwrap().status(), StatusCode::OK);
        let new = event_data(&mut body, "state").await;
        assert_ne!(new["since"], human["since"]);
        let timed_out = event_data(&mut body, "input").await;
        assert_eq!(timed_out["since"], new["since"]);
        assert_eq!(timed_out["rects"], serde_json::json!([]));
        drop(body);
        assert_eq!(takeover.shared.input_activity.receiver_count(), 0);
    }

    async fn event_data(body: &mut Body, name: &str) -> serde_json::Value {
        use http_body_util::BodyExt as _;
        let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
        let text = std::str::from_utf8(&data).unwrap();
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap(), format!("event: {name}"));
        serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn clipboard_requires_auth_origin_and_current_human_cycle() {
        use tower::ServiceExt as _;
        let dir = tempfile::tempdir().unwrap();
        let gate = ControlGate::new();
        let t = Takeover::start_with_liveness(
            TakeoverConfig {
                bind: None,
                public_url: Some(Url::parse("https://desk.example/").unwrap()),
                token: Some("test-token".into()),
            },
            dir.path().join("nonexistent-wayland.sock"),
            gate.clone(),
            Arc::default(),
            None,
        )
        .await
        .unwrap();
        let take = || async {
            let Holder::Human { since, .. } = gate.take(None).await.unwrap() else {
                panic!("not human")
            };
            url::form_urlencoded::Serializer::new(String::new())
                .append_pair("since", &since.to_rfc3339())
                .finish()
        };
        let call = |method, cycle: &str, origin, token: &str, body: &'static [u8]| {
            let req = Request::builder()
                .method(method)
                .uri(format!("/clipboard?{cycle}"))
                .header("origin", origin)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body))
                .unwrap();
            t.router().oneshot(req)
        };
        let cycle = take().await;
        let req = |method, cycle: &str, body| {
            call(method, cycle, "https://desk.example", "test-token", body)
        };
        assert_eq!(
            call("POST", &cycle, "https://desk.example", "wrong", b"text")
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call("GET", &cycle, "https://other.example", "test-token", b"")
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            req("POST", &cycle, b"\xff").await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
        gate.release(None);
        assert_eq!(
            req("POST", &cycle, b"text").await.unwrap().status(),
            StatusCode::CONFLICT
        );
        let current = take().await;
        assert_ne!(cycle, current);
        assert_eq!(
            req("GET", &cycle, b"").await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            req("POST", &cycle, b"text").await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            req("POST", &current, b"").await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn mounted_page_follows_a_public_url_set_later() {
        use tower::ServiceExt as _;
        let dir = tempfile::tempdir().unwrap();
        let gate = ControlGate::new();
        let config = TakeoverConfig {
            bind: None,
            public_url: Some(Url::parse("https://desk.example/old/").unwrap()),
            token: Some("t0k".into()),
        };
        let t = Takeover::start(config, dir.path().join("nonexistent-wayland.sock"), gate)
            .await
            .unwrap();
        assert_eq!(t.local_addr(), None);
        assert!(
            TakeoverConfig {
                bind: None,
                ..Default::default()
            }
            .public_url
            .is_none()
        );
        t.set_public_url(Url::parse("https://desk.example/v1/takeover/k1").unwrap())
            .unwrap();
        assert_eq!(
            t.url().as_str(),
            "https://desk.example/v1/takeover/k1/?token=t0k"
        );
        assert!(
            t.set_public_url(Url::parse("ftp://desk.example/").unwrap())
                .is_err()
        );
        let call = |uri: &str, origin: Option<&str>| {
            let mut req = axum::http::Request::get(uri).header("host", "127.0.0.1:9");
            if let Some(o) = origin {
                req = req.header("origin", o);
            }
            t.router().oneshot(req.body(Body::empty()).unwrap())
        };
        let page = call("/?token=t0k", None).await.unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        let cookie = page.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cookie.contains("Path=/v1/takeover/k1/") && cookie.contains("; Secure"),
            "{cookie}"
        );
        let status = |r: Response| r.status();
        assert_eq!(
            status(
                call("/state?token=t0k", Some("https://desk.example"))
                    .await
                    .unwrap()
            ),
            StatusCode::OK,
            "the public origin may drive the page through a proxy"
        );
        assert_eq!(
            status(
                call("/state?token=t0k", Some("https://other.example"))
                    .await
                    .unwrap()
            ),
            StatusCode::FORBIDDEN
        );
        let router = t.router();
        t.shutdown().await;
        let gone = router
            .oneshot(
                axum::http::Request::get("/state?token=t0k")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::GONE);
    }
}
