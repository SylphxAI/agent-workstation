//! The session's one browser and its web operations.
//!
//! The browser runs headful on the session's Wayland desktop with a
//! persistent, caller-owned profile directory. Web operations drive that same
//! window over the browser's loopback DevTools endpoint. Ordinary input uses
//! trusted browser events; secret fills use a node-bound isolated-world DOM
//! operation so origin validation and insertion cannot be separated by focus
//! changes or navigation. No fingerprint-spoofing scripts are injected.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::process::{Child, Command};

use crate::cdp::{Cdp, Disruption};
use crate::error::{Error, Result};
use crate::fingerprint::Fingerprint;
use crate::telemetry::{self, Event, Metrics, Traceparent};

mod extensions;
pub(crate) mod in_context_fetch;
mod keys;
mod snapshot;
use snapshot::{Capture, Frames};
pub use snapshot::{Overlay, SnapshotDelta};
mod webauthn;
pub(crate) mod webauthn_proxy;
mod webmcp;
pub use in_context_fetch::InContextFetchResponse;
pub use webauthn_proxy::WebAuthnCeremonyLease;
pub use webmcp::{
    WEBMCP_DEFAULT_TIMEOUT_MS, WEBMCP_MAX_TIMEOUT_MS, WebMcpDiscovery, WebMcpResult, WebMcpTool,
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(45);
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Snapshot text beyond this many lines is cut.
const MAX_SNAPSHOT_LINES: usize = 2_000;

/// How to launch the browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserConfig {
    /// Chromium-family binary.
    pub binary: PathBuf,
    /// When set, the fingerprint seed is passed as `<flag>=<seed>` (for
    /// browser builds that derive their fingerprint from a seed).
    pub seed_flag: Option<String>,
    /// Extra arguments appended verbatim.
    pub extra_args: Vec<String>,
    /// Optional executable and leading arguments prepended to the browser command.
    /// Empty launches the browser directly; entries are passed verbatim, not through a shell.
    /// The wrapper should exec the browser so the owned child receives shutdown signals.
    pub wrapper: Vec<String>,
    /// Clear the inherited environment instead of only removing `DISPLAY`.
    pub clear_env: bool,
    /// Environment applied after inheritance is cleared or `DISPLAY` is removed,
    /// but before the authoritative desktop and fingerprint environment.
    pub extra_env: Vec<(String, String)>,
}

impl BrowserConfig {
    /// Launch flag that enables the CDP Extensions domain in Chromium.
    pub const EXTENSION_DEBUGGING_FLAG: &str = "--enable-unsafe-extension-debugging";

    /// A direct-launch config for `binary` with inherited environment and no extras.
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            seed_flag: None,
            extra_args: Vec::new(),
            wrapper: Vec::new(),
            clear_env: false,
            extra_env: Vec::new(),
        }
    }

    /// Enable CDP unpacked-extension loading required by origin-bound WebAuthn
    /// ceremony leases ([`Web::arm_webauthn_ceremony`]).
    pub fn enable_webauthn_proxy(&mut self) -> &mut Self {
        self.enable_extension_debugging()
    }

    /// Opt in to CDP extension management (off by default). Only enable this
    /// on caller-controlled profiles with a trusted DevTools endpoint.
    pub fn enable_extension_debugging(&mut self) -> &mut Self {
        let flag = Self::EXTENSION_DEBUGGING_FLAG;
        if !self.extra_args.iter().any(|arg| arg == flag) {
            self.extra_args.push(flag.to_owned());
        }
        self
    }

    /// Browser arguments only, excluding any wrapper (exposed for inspection).
    pub fn args(
        &self,
        user_data_dir: &Path,
        fp: &Fingerprint,
        proxy_url: Option<&str>,
        start_url: &str,
    ) -> Vec<String> {
        let mut a = vec![
            "--ozone-platform=wayland".to_string(),
            format!("--user-data-dir={}", user_data_dir.display()),
            "--remote-debugging-port=0".into(),
            "--remote-debugging-address=127.0.0.1".into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--password-store=basic".into(),
            "--start-maximized".into(),
            format!("--accept-lang={}", fp.accept_language()),
            format!(
                "--lang={}",
                fp.languages.first().map(String::as_str).unwrap_or("en-US")
            ),
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
        ];
        if let Some(flag) = &self.seed_flag {
            a.push(format!("{flag}={}", fp.seed));
        }
        if let Some(p) = proxy_url {
            a.push(format!("--proxy-server={p}"));
        }
        a.extend(self.extra_args.iter().cloned());
        a.push(start_url.to_string());
        a
    }

    fn build_command(
        &self,
        desktop_env: &[(String, String)],
        user_data_dir: &Path,
        fp: &Fingerprint,
        proxy_url: Option<&str>,
    ) -> Command {
        let mut cmd = match self.wrapper.split_first() {
            Some((program, prefix)) => {
                let mut cmd = Command::new(program);
                cmd.args(prefix).arg(&self.binary);
                cmd
            }
            None => Command::new(&self.binary),
        };
        cmd.args(self.args(user_data_dir, fp, proxy_url, "about:blank"));
        if self.clear_env {
            cmd.env_clear();
        } else {
            cmd.env_remove("DISPLAY");
        }
        cmd.envs(self.extra_env.iter().cloned())
            .envs(desktop_env.iter().cloned())
            .envs(fp.launch_env())
            // LC_ALL takes precedence over LANG even when inherited from a wrapper.
            .env_remove("LC_ALL")
            .env_remove("AGENT_TRACEPARENT");
        // Explicit session bus configuration wins over inherited or caller-provided
        // discovery hints. An empty address disables host session-bus discovery.
        if let Some((_, bus)) = desktop_env
            .iter()
            .find(|(key, _)| key == "DBUS_SESSION_BUS_ADDRESS")
        {
            for key in [
                "AT_SPI_BUS_ADDRESS",
                "DBUS_STARTER_ADDRESS",
                "DBUS_STARTER_BUS_TYPE",
                "NO_AT_BRIDGE",
                "DISPLAY",
            ] {
                cmd.env_remove(key);
            }
            if !bus.is_empty() {
                cmd.arg("--force-renderer-accessibility");
                // Chromium gates its Linux ATK bridge separately from the renderer tree.
                cmd.env("ACCESSIBILITY_ENABLED", "1");
            } else {
                // An explicit invalid address prevents libdbus autolaunch.
                cmd.env("DBUS_SESSION_BUS_ADDRESS", "disabled:");
                cmd.env("ACCESSIBILITY_ENABLED", "0");
            }
        }
        cmd
    }
}

/// The running browser.
#[derive(Debug)]
pub struct Browser {
    child: Child,
    endpoint: String,
}

impl Browser {
    /// Launch on the desktop reached through `desktop_env`.
    pub async fn launch(
        config: &BrowserConfig,
        desktop_env: &[(String, String)],
        user_data_dir: &Path,
        fp: &Fingerprint,
        proxy_url: Option<&str>,
        log: &Path,
    ) -> Result<Self> {
        fp.validate()?;
        std::fs::create_dir_all(user_data_dir)?;
        crate::profile::clear_stale_singleton(user_data_dir)?;
        let port_file = user_data_dir.join("DevToolsActivePort");
        if let Err(e) = std::fs::remove_file(&port_file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        let log = std::fs::File::create(log)?;
        let mut cmd = config.build_command(desktop_env, user_data_dir, fp, proxy_url);
        cmd.stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| {
            Error::Process(format!("cannot start {}: {e}", config.binary.display()))
        })?;
        let deadline = Instant::now() + LAUNCH_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(Error::Process(format!(
                    "browser exited during start-up: {status}"
                )));
            }
            if let Some((port, path)) = read_port_file(&port_file)
                && tokio::net::TcpStream::connect(("127.0.0.1", port))
                    .await
                    .is_ok()
            {
                return Ok(Self {
                    child,
                    endpoint: format!("ws://127.0.0.1:{port}{path}"),
                });
            }
            if Instant::now() >= deadline {
                if let Err(e) = child.kill().await {
                    telemetry::fault("browser_launch_cleanup", &e.into());
                }
                return Err(Error::Timeout("browser DevTools endpoint".into()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn pid(&self) -> Result<u32> {
        self.child
            .id()
            .ok_or_else(|| Error::Process("browser exited during start-up".into()))
    }

    /// Browser-level DevTools WebSocket URL (loopback).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Whether the browser is alive.
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Close gracefully (flushing the profile), then kill after a grace period.
    ///
    /// Close tabs first and give Chromium time to exit as it would when the
    /// last window is closed. On Unix, use Chromium's OS shutdown handler if
    /// a keepalive (such as extension activity) holds the process open, or
    /// if DevTools is unavailable. `Browser.close` is a fallback because it
    /// can crash Chromium when a native bubble is open.
    pub async fn shutdown(mut self) {
        self.shutdown_child().await;
    }

    async fn shutdown_child(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let mut cdp = soft("cdp_shutdown_connect", Cdp::connect(&self.endpoint).await);
        if let Some(cdp) = &mut cdp {
            for page in soft("cdp_shutdown_pages", cdp.pages().await).unwrap_or_default() {
                if let Some(id) = page["targetId"].as_str() {
                    soft(
                        "cdp_shutdown_tab",
                        cdp.call_in(
                            None,
                            "Target.closeTarget",
                            json!({ "targetId": id }),
                            Duration::from_secs(3),
                        )
                        .await,
                    );
                }
            }
            if self.wait_for_exit().await {
                return;
            }
        }

        #[cfg(unix)]
        if let Some(pid) = self.child.id().and_then(|id| {
            i32::try_from(id)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        }) {
            // Signal only the owned, unreaped child, not its process group:
            // Chromium needs its subprocesses alive during the profile flush.
            if rustix::process::kill_process(pid, rustix::process::Signal::TERM).is_ok()
                && self.wait_for_exit().await
            {
                return;
            }
        }

        if let Some(cdp) = &mut cdp {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            soft(
                "cdp_shutdown_browser",
                cdp.call_in(None, "Browser.close", json!({}), Duration::from_secs(3))
                    .await,
            );
        }
        if !self.wait_for_exit().await {
            telemetry::fault(
                "browser_shutdown",
                &Error::Timeout("browser shutdown".into()),
            );
            if let Err(e) = self.child.kill().await {
                telemetry::fault("browser_kill", &e.into());
            }
        }
    }

    async fn wait_for_exit(&mut self) -> bool {
        matches!(
            tokio::time::timeout(SHUTDOWN_GRACE, self.child.wait()).await,
            Ok(Ok(_))
        )
    }
}

/// Read the focused sway Chromium window without using or activating the
/// agent's Web tab. An unavailable/ambiguous observation returns no metadata.
#[cfg(target_os = "linux")]
pub(crate) async fn editable_context(
    endpoint: &str,
    window: [i32; 4],
) -> Option<crate::takeover::InputContext> {
    let [_, _, width, height] = window;
    if width <= 0 || height <= 0 {
        return None;
    }
    soft(
        "cdp_editable_observer",
        tokio::time::timeout(Duration::from_millis(300), read_editables(endpoint, window))
            .await
            .map_err(|_| Error::Timeout("editable observation".into())),
    )
    .flatten()
}

#[cfg(target_os = "linux")]
async fn read_editables(endpoint: &str, window: [i32; 4]) -> Option<crate::takeover::InputContext> {
    use crate::takeover::{InputContext, InputPurpose};
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Probe {
        active: bool,
        hint: String,
        rects: Vec<[i32; 4]>,
    }
    let mut cdp = soft("cdp_editable_observer", Cdp::connect(endpoint).await)?;
    let pages = soft("cdp_editable_observer", cdp.pages().await)?;
    if pages.len() > 64 {
        return None;
    }
    let mut selected = None;
    for page in pages {
        let target = page["targetId"].as_str()?;
        let info = soft(
            "cdp_editable_observer",
            cdp.call_in(
                None,
                "Browser.getWindowForTarget",
                json!({"targetId": target}),
                Duration::from_millis(100),
            )
            .await,
        )?;
        let bounds = &info["bounds"];
        if bounds["windowState"] == "minimized" {
            continue;
        }
        // Ozone/Wayland does not expose global window positions. Chromium's
        // normal window bounds can include invisible client-side shadows
        // (+20 px on both axes); sway reports the actual window geometry.
        // Visibility alone is not enough: two windows' selected tabs can
        // BOTH be visible and claim document focus. Refuse ambiguous matches.
        let dw = bounds["width"]
            .as_i64()?
            .checked_sub(i64::from(window[2]))?;
        let dh = bounds["height"]
            .as_i64()?
            .checked_sub(i64::from(window[3]))?;
        if !(-2..=24).contains(&dw) || !(-2..=24).contains(&dh) {
            continue;
        }
        let session = soft("cdp_editable_observer", cdp.attach(target).await)?;
        let tree = soft(
            "cdp_editable_observer",
            cdp.call("Page.getFrameTree", json!({})).await,
        )?;
        let frame = &tree["frameTree"]["frame"];
        let frame_id = frame["id"].as_str()?;
        let loader_id = frame["loaderId"].as_str()?;
        let world = soft(
            "cdp_editable_observer",
            cdp.call(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id, "worldName": "takeover-input-observer"
                }),
            )
            .await,
        )?;
        let context = world["executionContextId"].as_i64()?;
        let visible = evaluate_input_probe(
            &mut cdp,
            &session,
            context,
            "document.visibilityState === 'visible'",
        )
        .await?
        .as_bool()?;
        if visible {
            if selected.is_some() {
                return None;
            }
            selected = Some((session, context, frame_id.to_owned(), loader_id.to_owned()));
        }
    }
    let (session, context, frame, loader) = selected?;
    let expression = format!("{}({})", include_str!("browser/editable.js"), json!(window));
    let value = evaluate_input_probe(&mut cdp, &session, context, &expression).await?;
    let current = soft(
        "cdp_editable_observer",
        cdp.call_in(
            Some(&session),
            "Page.getFrameTree",
            json!({}),
            Duration::from_millis(100),
        )
        .await,
    )?;
    let current = &current["frameTree"]["frame"];
    if current["id"].as_str()? != frame || current["loaderId"].as_str()? != loader {
        return None;
    }
    let mut probe: Probe = serde_json::from_value(value).ok()?;
    if probe.rects.len() > 64 {
        return None;
    }
    probe.rects.sort_unstable();
    probe.rects.dedup();
    Some(InputContext {
        active: probe.active,
        purpose: match probe.hint.as_str() {
            "email" => InputPurpose::Email,
            "url" => InputPurpose::Url,
            "search" => InputPurpose::Search,
            "decimal" => InputPurpose::Decimal,
            _ => InputPurpose::Text,
        },
        rects: probe.rects,
    })
}

#[cfg(target_os = "linux")]
async fn evaluate_input_probe(
    cdp: &mut Cdp,
    session: &str,
    context: i64,
    expression: &str,
) -> Option<Value> {
    let mut response = soft(
        "cdp_editable_observer",
        cdp.call_in(
            Some(session),
            "Runtime.evaluate",
            json!({
                "contextId": context, "expression": expression,
                "returnByValue": true, "silent": true, "disableBreaks": true, "timeout": 40,
            }),
            Duration::from_millis(100),
        )
        .await,
    )?;
    if response.get("exceptionDetails").is_some() {
        return None;
    }
    response.get_mut("result")?.as_object_mut()?.remove("value")
}

fn soft<T>(action: &'static str, result: Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            telemetry::fault(action, &error);
            None
        }
    }
}

fn read_port_file(path: &Path) -> Option<(u16, String)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok()?;
    let path = lines.next()?.trim().to_string();
    (port != 0 && path.starts_with("/devtools/browser/")).then_some((port, path))
}

/// A tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Tab {
    /// Target id.
    pub id: String,
    /// Current URL.
    pub url: String,
    /// Title.
    pub title: String,
    /// Whether web operations act on this tab.
    pub active: bool,
}

/// An accessibility snapshot of the active tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    /// Snapshot id, unique for the life of the browser. Qualified refs
    /// (`@<id>:e3`) name it.
    pub id: String,
    /// Page URL.
    pub url: String,
    /// Indented outline with control states; interactive lines with refs end in `[@eN]`.
    pub text: String,
    /// Number of refs issued.
    pub refs: usize,
}

/// What a web operation acts on.
///
/// Refs come from the latest [`Snapshot`] and are bound to the document each
/// was taken from: any navigation of that document (a link, a form, a
/// script, history, reload) invalidates them, and a newer snapshot replaces
/// them. CSS selectors resolve in the active tab's main document at the
/// moment of the call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Locator {
    /// `@e3` or `e3` (the latest snapshot), or `@<snapshot id>:e3`.
    Ref {
        /// The snapshot the ref was issued by, when qualified.
        snapshot: Option<String>,
        /// `e3`.
        id: String,
    },
    /// A CSS selector.
    Css(String),
}

impl Locator {
    /// `@e3`, `e3` and `@<snapshot>:e3` are refs; anything else is a CSS
    /// selector. A malformed `@` ref is refused rather than read as CSS.
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(Error::InvalidInput("empty element locator".into()));
        }
        let body = s.strip_prefix('@');
        let candidate = body.unwrap_or(s);
        let (snapshot, id) = match candidate.rsplit_once(':') {
            Some((snap, id)) if body.is_some() => (Some(snap), id),
            _ => (None, candidate),
        };
        let is_ref = id.len() > 1
            && id.starts_with('e')
            && id[1..].bytes().all(|b| b.is_ascii_digit())
            && snapshot.is_none_or(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            });
        match (is_ref, body.is_some()) {
            (true, _) => Ok(Locator::Ref {
                snapshot: snapshot.map(String::from),
                id: id.to_string(),
            }),
            (false, true) => Err(Error::InvalidInput(format!(
                "{s:?} is not a ref; refs look like @e3 or @<snapshot id>:e3"
            ))),
            (false, false) => Ok(Locator::Css(s.to_string())),
        }
    }
}

/// A web-page image.
#[derive(Clone, PartialEq, Eq)]
pub struct PageImage {
    /// PNG bytes.
    pub png: Vec<u8>,
    /// Width in CSS pixels.
    pub width: u32,
    /// Height in CSS pixels.
    pub height: u32,
    /// Whether a full-page capture was cut at [`MAX_PAGE_HEIGHT`].
    pub truncated: bool,
}

impl std::fmt::Debug for PageImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "PageImage({}x{}{})",
            self.width,
            self.height,
            if self.truncated { ", truncated" } else { "" }
        )
    }
}

/// Tallest full-page capture, in CSS pixels; taller pages are cut.
pub const MAX_PAGE_HEIGHT: u32 = 16_384;

/// A cookie, in DevTools field names. Reads fill every field the browser
/// knows; writes need `name`, `value`, and `url` or `domain`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cookie {
    /// Name.
    pub name: String,
    /// Value.
    pub value: String,
    /// URL the cookie is set for (writes only): domain, path and secure
    /// default from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Expiry, seconds since the Unix epoch; absent or negative for a
    /// session cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
    /// `HttpOnly`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_only: Option<bool>,
    /// `Secure`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
    /// `Strict`, `Lax` or `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
}

const SECRET_FILL: &str = r#"function(expected, value) {
    if (this.ownerDocument !== document || !this.isConnected ||
        (expected !== null && (globalThis.origin === 'null' || globalThis.origin !== expected)))
        return 'refused';
    if (this.matches(':disabled') || this.readOnly) return 'unsupported';
    let prototype;
    if (this instanceof HTMLInputElement) {
        if (!['text', 'search', 'tel', 'url', 'email', 'password'].includes(this.type))
            return 'unsupported';
        prototype = HTMLInputElement.prototype;
    }
    else if (this instanceof HTMLTextAreaElement) prototype = HTMLTextAreaElement.prototype;
    else return 'unsupported';
    Object.getOwnPropertyDescriptor(prototype, 'value').set.call(this, value);
    this.dispatchEvent(new Event('input', {bubbles: true, composed: true}));
    this.dispatchEvent(new Event('change', {bubbles: true}));
    return 'ok';
}"#;

const INTERACTIVE: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "option",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "tab",
    "switch",
    "slider",
    "spinbutton",
    "treeitem",
];
const STRUCTURAL: &[&str] = &[
    "heading",
    "img",
    "dialog",
    "alert",
    "table",
    "row",
    "cell",
    "list",
    "listitem",
    "navigation",
    "main",
    "form",
    "Iframe",
];

/// A DOM node an operation acts on, with the document it belongs to.
#[derive(Clone, Debug)]
struct NodeRef {
    backend: i64,
    frame: String,
    session: String,
}

/// A snapshot node in the active tab's top document, for use on another DevTools attachment.
/// Recheck the frame and loader on that attachment before using the backend ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopDocumentNode {
    /// DevTools backend DOM node ID.
    pub backend_node_id: i64,
    /// DevTools frame ID of the top document.
    pub frame_id: String,
    /// DevTools loader ID of the document that owns the node.
    pub loader_id: String,
}

/// The refs of the latest snapshot and the documents they point into.
#[derive(Debug)]
struct Refs {
    id: String,
    nodes: HashMap<String, NodeRef>,
    frames: Frames,
}

/// Web operations over one DevTools connection.
#[derive(Debug)]
pub struct Web {
    cdp: Cdp,
    active: Option<String>,
    refs: Option<Refs>,
    /// Why the latest snapshot's refs were dropped, for the stale-ref error.
    dropped: Option<String>,
    nonce: String,
    snapshots: u64,
    capture: Capture,
    cdp_reconnects: u64,
    recovery_attempted: bool,
    /// Keys a page holds down (`key_down` without `key_up`), in press order.
    held: Vec<keys::Key>,
    /// Whether an origin-bound WebAuthn proxy ceremony lease is currently armed.
    webauthn_proxy_active: Arc<AtomicBool>,
    webmcp_registry: String,
    webmcp_discovery: Option<webmcp::Discovery>,
    webmcp_worker: Option<tokio::task::JoinHandle<()>>,
}

// Inputs are serialized as an argument, never interpolated into source.
const HANDOFF_READ: &str = r#"function(selectors) {
    let truncated = false;
    const bound = (s, n) => { if (s.length > n) truncated = true; return s.slice(0, n); };
    const controls = document.querySelectorAll('input,textarea');
    if (controls.length > 256) truncated = true;
    const forms = [];
    for (let i = 0; i < Math.min(controls.length, 256); i++) {
        const e = controls[i];
        const tag = e.localName;
        const proto = tag === 'input' ? HTMLInputElement.prototype : HTMLTextAreaElement.prototype;
        const value = Object.getOwnPropertyDescriptor(proto, 'value').get.call(e);
        forms.push({tag, id: bound(e.getAttribute('id') || '', 1024),
            name: bound(e.getAttribute('name') || '', 1024), value_nonempty: value.length > 0});
    }
    const predicates = selectors.map(selector => {
        const nodes = document.querySelectorAll(selector);
        if (nodes.length > 256) truncated = true;
        let visible = false;
        for (let i = 0; i < Math.min(nodes.length, 256); i++) {
            if (nodes[i].checkVisibility({checkOpacity: true, checkVisibilityCSS: true})) visible = true;
        }
        return {matched: nodes.length > 0, visible};
    });
    const url = bound(location.href, 8192);
    return {target_id: '', url, forms, selectors: predicates, truncated};
}"#;

impl Web {
    // Fixed read in an isolated world: page scripts cannot replace the DOM
    // getters. No caller code, DOM writes, target activation or ordinary refs.
    pub(crate) async fn handoff_evidence(
        &mut self,
        selectors: &[&str],
    ) -> Result<crate::PageEvidence> {
        let refused = || Error::Refused("handoff document unreadable or replaced".into());
        let target = self.active.clone().ok_or_else(refused)?;
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        cdp.attach(&target).await?;
        let info = cdp.call("Target.getTargetInfo", json!({})).await?;
        if info["targetInfo"]["targetId"].as_str() != Some(target.as_str()) {
            return Err(refused());
        }
        let before = cdp.call("Page.getFrameTree", json!({})).await?;
        let frame = &before["frameTree"]["frame"];
        let id = frame["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(refused)?;
        if frame["loaderId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            return Err(refused());
        }
        let world = cdp
            .call(
                "Page.createIsolatedWorld",
                json!({
                    "frameId": id, "worldName": "handoff-read"
                }),
            )
            .await?;
        let context = world["executionContextId"].as_i64().ok_or_else(refused)?;
        let read = cdp
            .call(
                "Runtime.callFunctionOn",
                json!({
                    "executionContextId": context,
                    "functionDeclaration": HANDOFF_READ,
                    "arguments": [{"value": selectors}],
                    "returnByValue": true,
                    "silent": true
                }),
            )
            .await?;
        if read.get("exceptionDetails").is_some() {
            return Err(refused());
        }
        let value = read["result"].get("value").cloned().ok_or_else(refused)?;
        let mut evidence: crate::PageEvidence =
            serde_json::from_value(value).map_err(|_| refused())?;
        let after = cdp.call("Page.getFrameTree", json!({})).await?;
        let current = &after["frameTree"]["frame"];
        if frame["id"] != current["id"]
            || frame["loaderId"] != current["loaderId"]
            || frame["url"] != current["url"]
            || self.active.as_ref() != Some(&target)
        {
            return Err(refused());
        }
        evidence.target_id = target;
        Ok(evidence)
    }

    /// Called only with agent admission fenced and its web operations drained.
    pub(crate) async fn suspend_for_human(&mut self) {
        self.drain_webmcp_worker().await;
        if self.cdp.is_connected() {
            soft("cdp_release_keys", self.release_keys().await);
            self.held.clear();
            self.drop_refs("human takeover; take a new snapshot");
            self.cdp.disconnect().await;
        }
    }

    /// Open directly at the destination, without attaching an automation
    /// session, running page scripts, or touching the previous tab.
    pub(crate) async fn clean_human_tab(&mut self, url: &str) -> Result<()> {
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        let result = cdp
            .call(
                "Target.createTarget",
                json!({"url": url, "background": false}),
            )
            .await?;
        self.active = Some(
            result["targetId"]
                .as_str()
                .ok_or_else(|| Error::protocol("createTarget returned no id"))?
                .to_owned(),
        );
        Ok(())
    }

    pub(crate) async fn resume_after_human(&mut self) -> Result<()> {
        if self.cdp.is_connected() {
            return Ok(());
        }
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        cdp.call("Target.setDiscoverTargets", json!({"discover": true}))
            .await?;
        let pages = cdp.pages().await?;
        let ids: Vec<_> = pages
            .iter()
            .filter_map(|p| p["targetId"].as_str())
            .collect();
        let target = self
            .active
            .as_deref()
            .filter(|id| ids.contains(id))
            .or_else(|| ids.first().copied());
        if let Some(target) = target {
            Self::attach_automation(&mut cdp, target).await?;
            self.active = Some(target.to_owned());
        } else {
            self.active = None;
        }
        self.cdp = cdp;
        self.recovery_attempted = false;
        self.cdp_reconnects = self.cdp_reconnects.saturating_add(1);
        Ok(())
    }

    async fn attach_automation(cdp: &mut Cdp, target: &str) -> Result<()> {
        cdp.attach(target).await?;
        for domain in ["Page.enable", "DOM.enable", "Accessibility.enable"] {
            cdp.call(domain, json!({})).await?;
        }
        Ok(())
    }

    /// Connect to the browser endpoint and attach to its first tab.
    pub async fn connect(endpoint: &str) -> Result<Self> {
        let mut web = Self {
            cdp: Cdp::connect(endpoint).await?,
            active: None,
            refs: None,
            dropped: None,
            nonce: nonce()?,
            snapshots: 0,
            capture: Capture::default(),
            cdp_reconnects: 0,
            recovery_attempted: false,
            held: Vec::new(),
            webauthn_proxy_active: Arc::new(AtomicBool::new(false)),
            webmcp_registry: webmcp::random_key()?,
            webmcp_discovery: None,
            webmcp_worker: None,
        };
        web.browser_call("Target.setDiscoverTargets", json!({ "discover": true }))
            .await?;
        let first = web
            .cdp
            .pages()
            .await?
            .into_iter()
            .find_map(|t| t["targetId"].as_str().map(String::from));
        match first {
            Some(id) => web.select_tab(&id).await?,
            None => {
                web.new_tab("about:blank").await?;
            }
        }
        web.observe_gpu().await;
        Ok(web)
    }

    async fn observe_gpu(&mut self) {
        let event = Event::new("gpu_init");
        if event.context().is_none() {
            return;
        }
        let probe = async {
            let mut probe = Cdp::connect(self.cdp.endpoint()).await?;
            probe
                .call_in(
                    None,
                    "SystemInfo.getInfo",
                    json!({}),
                    Duration::from_secs(2),
                )
                .await
        };
        let info = tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .unwrap_or_else(|_| Err(Error::Timeout("GPU information".into())));
        let metrics = info.as_ref().map(gpu_metrics).unwrap_or_default();
        event.finish(&info, metrics);
    }

    pub(super) async fn finish_action<T>(
        &mut self,
        event: Event,
        result: &Result<T>,
        mut metrics: Metrics,
    ) {
        if result.is_err() {
            Traceparent::scope(event.context().or(Traceparent::current()), self.heal_cdp()).await;
        }
        metrics.cdp_reconnects = Some(self.cdp_reconnects);
        metrics.cdp_event_drops = Some(self.cdp.dropped_events());
        event.finish(result, metrics);
    }

    /// One bounded recovery per disruption, never replay a caller's action.
    /// A known modal belongs to the caller: losing a command is not consent
    /// to accept or dismiss a prompt (especially beforeunload).
    pub(crate) async fn heal_cdp(&mut self) {
        let Some(disruption) = self.cdp.disruption() else {
            return;
        };
        if self.recovery_attempted || self.cdp.pending_dialog().is_some() {
            return;
        }
        self.recovery_attempted = true;
        let mut event = Event::new("cdp_recovery");
        let (error, actuator) = match disruption {
            Disruption::Socket => ("cdp_disconnected", "reattach_target"),
            Disruption::Timeout => ("cdp_timeout", "interrupt_and_reattach"),
            Disruption::RendererCrash => ("renderer_crash", "reload_renderer"),
        };
        event.mark(error);
        let result =
            tokio::time::timeout(Duration::from_secs(8), self.recover_target(disruption)).await;
        let status = match result {
            Ok(Ok(())) => {
                self.recovery_attempted = false;
                event.mark("renderer_responsive");
                "self_healed"
            }
            Ok(Err(_)) => {
                event.mark("recovery_failed");
                "terminal_failure"
            }
            Err(_) => {
                event.mark("recovery_deadline");
                "terminal_failure"
            }
        };
        event.complete(
            status,
            Some(error),
            Some(actuator),
            Metrics {
                cdp_reconnects: Some(self.cdp_reconnects),
                ..Metrics::default()
            },
        );
    }

    async fn recover_target(&mut self, disruption: Disruption) -> Result<()> {
        let target = self.active.as_deref().ok_or(Error::Closed)?;
        if disruption == Disruption::Timeout && self.cdp.is_healthy() {
            let session = self.cdp.session_id().map(str::to_owned);
            match self
                .cdp
                .call_in(
                    session.as_deref(),
                    "Runtime.terminateExecution",
                    json!({}),
                    Duration::from_secs(2),
                )
                .await
            {
                Ok(_) => {}
                Err(Error::DialogOpen) => return Err(Error::DialogOpen),
                Err(error) => telemetry::fault("cdp_interrupt", &error),
            }
        }
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        cdp.call("Target.setDiscoverTargets", json!({"discover":true}))
            .await?;
        cdp.attach(target).await?;
        if disruption == Disruption::RendererCrash {
            cdp.call("Page.reload", json!({})).await?;
        }
        for domain in ["Page.enable", "DOM.enable", "Accessibility.enable"] {
            cdp.call(domain, json!({})).await?;
        }
        cdp.call("Page.getFrameTree", json!({})).await?;
        self.drop_refs("CDP target was recovered; take a new snapshot");
        self.capture = Capture::default();
        self.held.clear();
        self.cdp = cdp;
        self.cdp_reconnects = self.cdp_reconnects.saturating_add(1);
        Ok(())
    }

    /// Observe a pending modal without issuing a renderer command.
    pub async fn pending_dialog(&mut self) -> Result<Option<crate::cdp::JavaScriptDialog>> {
        self.cdp.drain_events().await?;
        Ok(self.cdp.pending_dialog().cloned())
    }

    /// Wait until the active tab has a modal, e.g. while using a second CDP connection.
    pub async fn wait_dialog(&mut self) -> Result<()> {
        let event = Event::new("wait_dialog");
        let result = self.cdp.wait_dialog().await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    /// Explicitly accept or dismiss the active tab's modal.
    pub async fn handle_dialog(&mut self, accept: bool, prompt_text: Option<&str>) -> Result<()> {
        let event = Event::new("handle_dialog");
        let result = self.handle_dialog_inner(accept, prompt_text).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn handle_dialog_inner(&mut self, accept: bool, prompt_text: Option<&str>) -> Result<()> {
        self.cdp.handle_dialog(accept, prompt_text).await
    }

    /// Open tabs.
    pub async fn tabs(&mut self) -> Result<Vec<Tab>> {
        let event = Event::new("tabs");
        let result = self.tabs_inner().await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn tabs_inner(&mut self) -> Result<Vec<Tab>> {
        Ok(self
            .cdp
            .pages()
            .await?
            .into_iter()
            .map(|t| {
                let id = t["targetId"].as_str().unwrap_or_default().to_string();
                Tab {
                    active: self.active.as_deref() == Some(id.as_str()),
                    url: t["url"].as_str().unwrap_or_default().into(),
                    title: t["title"].as_str().unwrap_or_default().into(),
                    id,
                }
            })
            .collect())
    }

    /// Fetch using this browser profile's credentials, without rendering the response.
    /// Each hop must match the exact or *.suffix host allowlist. Only HTTPS and
    /// explicitly listed loopback HTTP hosts are accepted. A 401 is returned as
    /// a terminal response, not retried. Normal browser cookie and network
    /// policies still apply. Requires Chromium support for hidden targets and
    /// streaming Fetch; it does not buffer an entire response as a fallback.
    /// Supply an allowed, non-privileged web origin for the synthetic page.
    /// Use a schemefully same-site origin when the request needs SameSite
    /// cookies. The origin itself is never fetched over the network.
    pub async fn fetch_in_context(
        &self,
        url: &str,
        bootstrap_origin: &str,
        allowed_hosts: &[&str],
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<InContextFetchResponse> {
        in_context_fetch::fetch(
            self.cdp.endpoint(),
            url,
            bootstrap_origin,
            allowed_hosts,
            max_bytes,
            timeout,
        )
        .await
    }

    pub(crate) fn cdp_endpoint(&self) -> &str {
        self.cdp.endpoint()
    }

    /// Open a tab at `url` and make it active.
    pub async fn new_tab(&mut self, url: &str) -> Result<String> {
        let event = Event::new("new_tab");
        let result = self.new_tab_inner(url).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn new_tab_inner(&mut self, url: &str) -> Result<String> {
        check_url(url)?;
        let r = self
            .browser_call("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let id = r["targetId"]
            .as_str()
            .ok_or_else(|| Error::Protocol("createTarget returned no id".into()))?
            .to_string();
        self.select_tab(&id).await?;
        if url != "about:blank" {
            self.navigate_page(url).await?;
        }
        Ok(id)
    }

    /// Make `id` the active tab: brought to front on the desktop, with
    /// keyboard focus in its page.
    pub async fn select_tab(&mut self, id: &str) -> Result<()> {
        // Held keys belong to the page that saw them go down.
        if self.active.is_some() {
            soft("cdp_release_keys", self.release_keys().await);
        }
        self.held.clear();
        self.browser_call("Target.activateTarget", json!({ "targetId": id }))
            .await?;
        Self::attach_automation(&mut self.cdp, id).await?;
        self.active = Some(id.to_string());
        self.drop_refs("another tab was selected");
        self.capture.sessions(&mut self.cdp).await?;
        self.focus_page().await
    }

    /// Close tab `id` and return once the browser has destroyed it. Closing
    /// the active tab activates the first remaining one; closing the last
    /// tab opens a blank one first, so the browser window never closes.
    pub async fn close_tab(&mut self, id: &str) -> Result<()> {
        let pages: Vec<String> = self
            .cdp
            .pages()
            .await?
            .into_iter()
            .filter_map(|t| t["targetId"].as_str().map(String::from))
            .collect();
        if !pages.iter().any(|p| p == id) {
            return Err(Error::NotFound(format!("no tab {id}")));
        }
        if pages.len() == 1 {
            self.new_tab("about:blank").await?;
        }
        let result = self
            .browser_call("Target.closeTarget", json!({ "targetId": id }))
            .await?;
        if result["success"].as_bool() != Some(true) {
            return Err(Error::Protocol("target close was not accepted".into()));
        }
        self.cdp
            .wait_target_destroyed(id, Duration::from_secs(10))
            .await?;
        if self.active.as_deref() == Some(id) {
            self.cdp.detach();
            self.active = None;
            let next = self
                .cdp
                .pages()
                .await?
                .into_iter()
                .filter_map(|t| t["targetId"].as_str().map(String::from))
                .find(|target| target != id)
                .ok_or_else(|| Error::Protocol("no tab remains after close".into()))?;
            self.select_tab(&next).await?;
        }
        Ok(())
    }

    /// Navigate the active tab and wait for the load. Keyboard focus moves
    /// into the page, as after typing an address.
    pub async fn navigate(&mut self, url: &str) -> Result<String> {
        let event = Event::new("navigate");
        let result = self.navigate_page(url).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn navigate_page(&mut self, url: &str) -> Result<String> {
        check_url(url)?;
        self.drop_refs("the page navigated");
        let r = self
            .cdp
            .call("Page.navigate", json!({ "url": url }))
            .await?;
        if let Some(err) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(Error::Protocol(format!("navigation failed: {err}")));
        }
        self.wait_loaded().await?;
        self.focus_page().await?;
        self.current_url().await
    }

    /// History back (`-1`) or forward (`1`).
    pub async fn history(&mut self, delta: i64) -> Result<String> {
        let event = Event::new("history");
        let result = self.history_inner(delta).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn history_inner(&mut self, delta: i64) -> Result<String> {
        let h = self
            .cdp
            .call("Page.getNavigationHistory", json!({}))
            .await?;
        let idx = h["currentIndex"].as_i64().unwrap_or(0) + delta;
        let entry = h["entries"]
            .get(idx as usize)
            .filter(|_| idx >= 0)
            .ok_or_else(|| Error::NotFound("no history entry".into()))?;
        self.drop_refs("the page navigated");
        self.cdp
            .call(
                "Page.navigateToHistoryEntry",
                json!({ "entryId": entry["id"] }),
            )
            .await?;
        self.wait_loaded().await?;
        self.focus_page().await?;
        self.current_url().await
    }

    /// Reload the active tab.
    pub async fn reload(&mut self) -> Result<String> {
        let event = Event::new("reload");
        let result = self.reload_inner().await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn reload_inner(&mut self) -> Result<String> {
        self.drop_refs("the page reloaded");
        self.cdp.call("Page.reload", json!({})).await?;
        self.wait_loaded().await?;
        self.focus_page().await?;
        self.current_url().await
    }

    /// URL of the active tab.
    pub async fn current_url(&mut self) -> Result<String> {
        // Browser-owned target metadata survives renderer replacement during
        // native navigation; Page.getNavigationHistory requires an active
        // renderer and can fail between the old page and its replacement.
        let id = self.active.clone().ok_or(Error::Closed)?;
        let result = self
            .browser_call("Target.getTargetInfo", json!({ "targetId": id }))
            .await?;
        result["targetInfo"]["url"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| Error::Protocol("target info missing URL".into()))
    }

    /// Visible text of the active tab (form field values are not included).
    pub async fn read(&mut self) -> Result<String> {
        let event = Event::new("read");
        let result = self.read_inner().await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn read_inner(&mut self) -> Result<String> {
        let r = self
            .cdp
            .call("Runtime.evaluate", json!({ "expression": "document.body ? document.body.innerText : ''", "returnByValue": true }))
            .await?;
        Ok(r["result"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// Resolve an `@eN` or `@<snapshot>:eN` from the latest snapshot of the active tab.
    /// Unlike ordinary actions, this rejects refs to child frames and does not act on the node.
    pub async fn resolve_top_document_ref(&mut self, target: &str) -> Result<TopDocumentNode> {
        let locator = Locator::parse(target)?;
        if !target.trim_start().starts_with('@') || !matches!(locator, Locator::Ref { .. }) {
            return Err(Error::InvalidInput(
                "expected an explicit snapshot ref".into(),
            ));
        }
        let frames = self.frames().await?;
        let node = self.resolve_in(target, locator, &frames).await?;
        if node.frame != frames.main {
            return Err(Error::StaleRef("ref does not name the top document".into()));
        }
        let loader_id = frames
            .get(&node.frame)
            .map(|f| &f.document.loader_id)
            .ok_or_else(|| Error::StaleRef("top document could not be verified".into()))?;
        Ok(TopDocumentNode {
            backend_node_id: node.backend,
            frame_id: node.frame,
            loader_id: loader_id.clone(),
        })
    }

    /// Set the files of a top-document file input, located by explicit snapshot
    /// ref or CSS selector. Paths must be caller-owned and remain unchanged
    /// while Chromium reads them; Chromium and this process share the filesystem.
    pub async fn set_file_input_files(&mut self, target: &str, files: &[PathBuf]) -> Result<()> {
        let event = Event::new("upload");
        let result = self.set_file_input_files_inner(target, files).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn set_file_input_files_inner(&mut self, target: &str, files: &[PathBuf]) -> Result<()> {
        if files.is_empty() {
            return Err(Error::InvalidInput(
                "at least one upload file is required".into(),
            ));
        }
        let mut paths = Vec::with_capacity(files.len());
        for file in files {
            let path = std::path::absolute(file)?;
            let invalid =
                || Error::InvalidInput("upload requires a regular file without symlinks".into());
            for (i, ancestor) in path.ancestors().enumerate() {
                let kind = tokio::fs::symlink_metadata(ancestor)
                    .await
                    .map_err(|_| invalid())?
                    .file_type();
                if kind.is_symlink() || (i == 0 && !kind.is_file()) {
                    return Err(invalid());
                }
            }
            paths.push(tokio::fs::canonicalize(path).await.map_err(|_| invalid())?);
        }
        let backend = if target.trim_start().starts_with('@') {
            self.resolve_top_document_ref(target).await?.backend_node_id
        } else {
            let frames = self.frames().await?;
            self.resolve_in(target, Locator::Css(target.trim().into()), &frames)
                .await?
                .backend
        };
        let described = self
            .cdp
            .call("DOM.describeNode", json!({"backendNodeId": backend}))
            .await?;
        let node = &described["node"];
        let attrs = node["attributes"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if node["namespaceURI"]
            .as_str()
            .is_some_and(|ns| ns != "http://www.w3.org/1999/xhtml")
            || !node["nodeName"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("input"))
            || !attrs.as_chunks::<2>().0.iter().any(|pair| {
                pair[0] == "type"
                    && pair[1]
                        .as_str()
                        .is_some_and(|t| t.eq_ignore_ascii_case("file"))
            })
        {
            return Err(Error::InvalidInput(
                "upload target must be an input of type file".into(),
            ));
        }
        if files.len() > 1
            && !attrs
                .as_chunks::<2>()
                .0
                .iter()
                .any(|pair| pair[0] == "multiple")
        {
            return Err(Error::InvalidInput(
                "upload target does not accept multiple files".into(),
            ));
        }
        let files: Vec<&str> = paths
            .iter()
            .map(|p| {
                p.to_str()
                    .ok_or_else(|| Error::InvalidInput("upload path is not UTF-8".into()))
            })
            .collect::<Result<_>>()?;
        self.cdp
            .call(
                "DOM.setFileInputFiles",
                json!({"backendNodeId": backend, "files": files}),
            )
            .await
            .map_err(|err| match err {
                Error::Protocol(_) => Error::Protocol("could not set file input".into()),
                other => other,
            })?;
        Ok(())
    }

    /// Click the element `target` names (a ref or a CSS selector). Keys held
    /// with [`Web::key_down`] apply as modifiers.
    pub async fn click(&mut self, target: &str) -> Result<()> {
        let event = Event::new("click");
        let result = self.click_inner(target).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn click_inner(&mut self, target: &str) -> Result<()> {
        let node = self.resolve(target).await?;
        let (x, y) = self.center(&node, target).await?;
        if matches!(Locator::parse(target)?, Locator::Ref { .. }) {
            self.resolve(target).await?;
        }
        let modifiers = self.held_modifiers();
        for (kind, count) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 1)] {
            self.cdp
                .call(
                    "Input.dispatchMouseEvent",
                    json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": count, "modifiers": modifiers }),
                )
                .await?;
        }
        Ok(())
    }

    /// Replace the value of the field `target` names with `text`, typed as
    /// trusted input. The field keeps focus.
    pub async fn fill(&mut self, target: &str, text: &str) -> Result<()> {
        let event = Event::new("type");
        let result = self.fill_inner(target, text).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn fill_inner(&mut self, target: &str, text: &str) -> Result<()> {
        let node = self.resolve(target).await?;
        self.focus_and_clear(&node).await?;
        self.cdp
            .call("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    /// Replace a field's value in its owning frame. Origin validation and
    /// insertion run synchronously on the same node in an isolated world.
    /// Input/change events are dispatched but are not trusted keyboard events.
    /// The secret is never returned or included in protocol error messages.
    pub async fn fill_secret(
        &mut self,
        target: &str,
        secret: &crate::Secret,
        expect_origin: Option<&str>,
    ) -> Result<()> {
        let event = Event::new("type");
        let result = self.fill_secret_inner(target, secret, expect_origin).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn fill_secret_inner(
        &mut self,
        target: &str,
        secret: &crate::Secret,
        expect_origin: Option<&str>,
    ) -> Result<()> {
        let node = self.resolve(target).await?;
        let refused = || Error::Refused("secret field changed or origin did not match".into());
        let world = self
            .node_call(
                &node,
                "Page.createIsolatedWorld",
                json!({
                    "frameId": node.frame, "worldName": "credential-fill"
                }),
            )
            .await
            .map_err(|_| refused())?;
        let context = world["executionContextId"].as_i64().ok_or_else(refused)?;
        let resolved = self
            .node_call(
                &node,
                "DOM.resolveNode",
                json!({
                    "backendNodeId": node.backend, "executionContextId": context
                }),
            )
            .await
            .map_err(|_| refused())?;
        let object = resolved["object"]["objectId"]
            .as_str()
            .ok_or_else(refused)?;
        // Never use focused-element input for secrets: a focus handler can
        // redirect it even without navigation. This function does not yield or
        // invoke page code until after its checks and native DOM mutation.
        let result = self
            .node_call(
                &node,
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object,
                    "functionDeclaration": SECRET_FILL,
                    "arguments": [{"value": expect_origin.map(|o| o.trim_end_matches('/'))},
                                  {"value": secret.expose()}],
                    "returnByValue": true,
                    "silent": true
                }),
            )
            .await;
        soft(
            "cdp_release_object",
            self.node_call(&node, "Runtime.releaseObject", json!({"objectId": object}))
                .await,
        );
        let result = result.map_err(|_| Error::Protocol("secret insertion failed".into()))?;
        if result.get("exceptionDetails").is_some() {
            return Err(Error::Protocol("secret insertion failed".into()));
        }
        match result["result"]["value"].as_str() {
            Some("ok") => Ok(()),
            Some("unsupported") => Err(Error::Unsupported(
                "secret fill requires an editable text field".into(),
            )),
            _ => Err(refused()),
        }
    }

    /// Focus the element `target` names.
    pub async fn focus(&mut self, target: &str) -> Result<()> {
        let event = Event::new("focus");
        let result = self.focus_inner(target).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn focus_inner(&mut self, target: &str) -> Result<()> {
        let node = self.resolve(target).await?;
        self.focus_page().await?;
        self.node_call(&node, "DOM.focus", json!({ "backendNodeId": node.backend }))
            .await?;
        Ok(())
    }

    /// Press a key chord such as `Enter` or `ctrl+a` inside the page: it
    /// reaches the page's focused element (never the address bar, and never
    /// a browser shortcut). Keyboard focus first moves into the page, so
    /// later desktop keys reach it too.
    pub async fn press(&mut self, chord: &str) -> Result<()> {
        let keys = keys::chord(chord)?;
        self.focus_page().await?;
        let mut modifiers = self.held_modifiers();
        for k in &keys {
            self.key_event(true, k, modifiers).await?;
            modifiers |= k.modifier;
        }
        for k in keys.iter().rev() {
            modifiers &= !k.modifier;
            self.key_event(false, k, modifiers).await?;
        }
        Ok(())
    }

    /// Press `chord` inside the page and hold it for `duration` (at most
    /// [`MAX_HOLD`]) before releasing it.
    pub async fn hold(&mut self, chord: &str, duration: Duration) -> Result<()> {
        if duration > MAX_HOLD {
            return Err(Error::InvalidInput(format!(
                "a key is held for at most {} s",
                MAX_HOLD.as_secs()
            )));
        }
        self.key_down(chord).await?;
        tokio::time::sleep(duration).await;
        self.key_up(chord).await
    }

    /// Press the keys of `chord` inside the page and keep them down until
    /// [`Web::key_up`] or [`Web::release_keys`]. Held modifiers apply to later
    /// keys and clicks.
    pub async fn key_down(&mut self, chord: &str) -> Result<()> {
        let keys = keys::chord(chord)?;
        self.focus_page().await?;
        for k in keys {
            if self.held.iter().any(|h| h.code == k.code && h.key == k.key) {
                continue;
            }
            let modifiers = self.held_modifiers();
            self.key_event(true, &k, modifiers).await?;
            self.held.push(k);
        }
        Ok(())
    }

    /// Release the keys of `chord` that are held.
    pub async fn key_up(&mut self, chord: &str) -> Result<()> {
        for k in keys::chord(chord)?.iter().rev() {
            if let Some(i) = self
                .held
                .iter()
                .position(|h| h.code == k.code && h.key == k.key)
            {
                let held = self.held.remove(i);
                let modifiers = self.held_modifiers();
                self.key_event(false, &held, modifiers).await?;
            }
        }
        Ok(())
    }

    /// Release every held key, last pressed first.
    pub async fn release_keys(&mut self) -> Result<()> {
        while let Some(k) = self.held.pop() {
            let modifiers = self.held_modifiers();
            self.key_event(false, &k, modifiers).await?;
        }
        Ok(())
    }

    /// Keys held with [`Web::key_down`], as `KeyboardEvent.key` names.
    pub fn held_keys(&self) -> Vec<String> {
        self.held.iter().map(|k| k.key.clone()).collect()
    }

    /// Evaluate `expression` in the page (awaiting a promise) and return its
    /// JSON value; `undefined` is `null`. A thrown exception is
    /// [`Error::Script`].
    pub async fn eval(&mut self, expression: &str) -> Result<Value> {
        let event = Event::new("eval");
        let result = self.eval_inner(expression).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn eval_inner(&mut self, expression: &str) -> Result<Value> {
        let r = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await?;
        if let Some(ex) = r.get("exceptionDetails") {
            let text = ex["exception"]["description"]
                .as_str()
                .or_else(|| ex["text"].as_str())
                .unwrap_or("exception");
            return Err(Error::Script(text.chars().take(2_000).collect()));
        }
        Ok(r["result"].get("value").cloned().unwrap_or(Value::Null))
    }

    /// The outer HTML of the element `target` names, or of the whole main
    /// document when `None`.
    pub async fn html(&mut self, target: Option<&str>) -> Result<String> {
        let event = Event::new("html");
        let result = self.html_inner(target).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn html_inner(&mut self, target: Option<&str>) -> Result<String> {
        let params = match target {
            Some(t) => json!({ "backendNodeId": self.resolve(t).await?.backend }),
            None => {
                let doc = self
                    .cdp
                    .call("DOM.getDocument", json!({ "depth": 0 }))
                    .await?;
                json!({ "nodeId": doc["root"]["nodeId"] })
            }
        };
        let r = self.cdp.call("DOM.getOuterHTML", params).await?;
        Ok(r["outerHTML"].as_str().unwrap_or_default().to_string())
    }

    /// Cookies sent to `urls` (the active page's URL when empty).
    pub async fn cookies(&mut self, urls: &[String]) -> Result<Vec<Cookie>> {
        let event = Event::new("cookies");
        let result = self.cookies_inner(urls).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn cookies_inner(&mut self, urls: &[String]) -> Result<Vec<Cookie>> {
        let urls = if urls.is_empty() {
            vec![self.current_url().await?]
        } else {
            urls.to_vec()
        };
        let r = self
            .cdp
            .call("Network.getCookies", json!({ "urls": urls }))
            .await?;
        serde_json::from_value(r["cookies"].clone())
            .map_err(|e| Error::Protocol(format!("cookies: {e}")))
    }

    /// Set cookies; each needs `url` or `domain`.
    pub async fn set_cookies(&mut self, cookies: &[Cookie]) -> Result<()> {
        let event = Event::new("set_cookies");
        let result = self.set_cookies_inner(cookies).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn set_cookies_inner(&mut self, cookies: &[Cookie]) -> Result<()> {
        if let Some(c) = cookies
            .iter()
            .find(|c| c.name.is_empty() || (c.url.is_none() && c.domain.is_none()))
        {
            return Err(Error::InvalidInput(format!(
                "cookie {:?} needs a name and a url or domain",
                c.name
            )));
        }
        self.cdp
            .call("Network.setCookies", json!({ "cookies": cookies }))
            .await
            .map_err(|e| Error::InvalidInput(format!("cookies refused: {e}")))?;
        Ok(())
    }

    /// Delete cookies named `name` that `url` would receive (the active
    /// page's URL when `None`).
    pub async fn delete_cookies(&mut self, name: &str, url: Option<&str>) -> Result<()> {
        let event = Event::new("delete_cookies");
        let result = self.delete_cookies_inner(name, url).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn delete_cookies_inner(&mut self, name: &str, url: Option<&str>) -> Result<()> {
        let url = match url {
            Some(u) => u.to_string(),
            None => self.current_url().await?,
        };
        self.cdp
            .call("Network.deleteCookies", json!({ "name": name, "url": url }))
            .await?;
        Ok(())
    }

    /// Delete every cookie of the profile.
    pub async fn clear_cookies(&mut self) -> Result<()> {
        let event = Event::new("clear_cookies");
        let result = self.clear_cookies_inner().await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn clear_cookies_inner(&mut self) -> Result<()> {
        self.browser_call("Storage.clearCookies", json!({})).await?;
        Ok(())
    }

    /// A PNG of the page: its viewport, or the whole scrollable page (cut at
    /// [`MAX_PAGE_HEIGHT`]). Browser chrome and native dialogs are not in it;
    /// a desktop screenshot shows those.
    pub async fn page_screenshot(&mut self, full_page: bool) -> Result<PageImage> {
        let event = Event::new("page_screenshot");
        let result = self.page_screenshot_inner(full_page).await;
        self.finish_action(event, &result, Metrics::default()).await;
        result
    }

    async fn page_screenshot_inner(&mut self, full_page: bool) -> Result<PageImage> {
        let metrics = self.cdp.call("Page.getLayoutMetrics", json!({})).await?;
        let size = |v: &Value| {
            (
                v["width"].as_f64().unwrap_or(0.0).ceil() as u32,
                v["height"].as_f64().unwrap_or(0.0).ceil() as u32,
            )
        };
        let (vw, vh) = size(&metrics["cssLayoutViewport"]);
        let (cw, ch) = size(&metrics["cssContentSize"]);
        let (width, height, truncated, params) = if full_page {
            let width = cw.max(vw).max(1);
            let full = ch.max(vh).max(1);
            let height = full.min(MAX_PAGE_HEIGHT);
            (
                width,
                height,
                full > height,
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": { "x": 0, "y": 0, "width": width, "height": height, "scale": 1 },
                }),
            )
        } else {
            (vw, vh, false, json!({ "format": "png" }))
        };
        let r = self.cdp.call("Page.captureScreenshot", params).await?;
        let png = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            r["data"].as_str().unwrap_or_default(),
        )
        .map_err(|e| Error::Protocol(format!("screenshot data: {e}")))?;
        Ok(PageImage {
            png,
            width,
            height,
            truncated,
        })
    }

    /// The node `target` names, in a document that is still current.
    async fn resolve(&mut self, target: &str) -> Result<NodeRef> {
        let frames = self.frames().await?;
        self.resolve_in(target, Locator::parse(target)?, &frames)
            .await
    }

    async fn resolve_in(
        &mut self,
        target: &str,
        locator: Locator,
        frames: &Frames,
    ) -> Result<NodeRef> {
        match locator {
            Locator::Css(selector) => {
                let doc = self
                    .cdp
                    .call("DOM.getDocument", json!({ "depth": 0 }))
                    .await?;
                let found = self
                    .cdp
                    .call(
                        "DOM.querySelector",
                        json!({ "nodeId": doc["root"]["nodeId"], "selector": selector }),
                    )
                    .await
                    .map_err(|e| Error::InvalidInput(format!("selector {selector:?}: {e}")))?;
                let node_id = found["nodeId"].as_i64().unwrap_or(0);
                if node_id == 0 {
                    return Err(Error::NotFound(format!("no element matches {selector:?}")));
                }
                let described = self
                    .cdp
                    .call("DOM.describeNode", json!({ "nodeId": node_id }))
                    .await?;
                let backend = described["node"]["backendNodeId"]
                    .as_i64()
                    .ok_or_else(|| Error::Protocol("node has no backend id".into()))?;
                Ok(NodeRef {
                    backend,
                    frame: frames.main.clone(),
                    session: frames.documents[0].session.clone(),
                })
            }
            Locator::Ref { snapshot, id } => {
                let Some(refs) = &self.refs else {
                    return Err(match &self.dropped {
                        Some(why) => Error::StaleRef(format!(
                            "{target}: {why} since the last snapshot; take a new snapshot"
                        )),
                        None => Error::NotFound(format!(
                            "{target}: no snapshot of this page yet; take one first"
                        )),
                    });
                };
                if let Some(s) = snapshot.as_deref()
                    && s != refs.id
                {
                    return Err(Error::StaleRef(format!(
                        "{target} names snapshot {s}, which snapshot {} replaced",
                        refs.id
                    )));
                }
                let navigated = frames.get(&frames.main) != refs.frames.get(&refs.frames.main);
                let node = refs.nodes.get(&id).cloned();
                let frame_navigated = node.as_ref().is_some_and(|n| {
                    frames.get(&n.frame).is_none()
                        || frames.get(&n.frame) != refs.frames.get(&n.frame)
                });
                if navigated {
                    self.drop_refs("the page navigated");
                    return Err(Error::StaleRef(format!(
                        "{target}: the page navigated since the last snapshot; take a new snapshot"
                    )));
                }
                let node = node.ok_or_else(|| {
                    Error::NotFound(format!("{target} is not in the latest snapshot"))
                })?;
                if frame_navigated {
                    return Err(Error::StaleRef(format!(
                        "{target}: its frame navigated since the last snapshot; take a new snapshot"
                    )));
                }
                Ok(node)
            }
        }
    }

    async fn frames(&mut self) -> Result<Frames> {
        self.capture.frames(&mut self.cdp).await
    }

    async fn node_call(&mut self, node: &NodeRef, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call_in(
                Some(&node.session),
                method,
                params,
                crate::cdp::CALL_TIMEOUT,
            )
            .await
    }

    fn drop_refs(&mut self, why: &str) {
        self.capture.reset();
        self.webmcp_discovery = None;
        if self.refs.take().is_some() || self.dropped.is_some() {
            self.dropped = Some(why.to_string());
        }
    }

    /// Hand native keyboard focus from the browser chrome (the address bar
    /// after a DevTools navigation) to the page.
    async fn focus_page(&mut self) -> Result<()> {
        self.cdp.call("Page.bringToFront", json!({})).await?;
        Ok(())
    }

    fn held_modifiers(&self) -> i64 {
        self.held.iter().fold(0, |m, k| m | k.modifier)
    }

    async fn key_event(&mut self, down: bool, k: &keys::Key, modifiers: i64) -> Result<()> {
        let text = if down { k.text_with(modifiers) } else { None };
        let kind = match (down, text.is_some()) {
            (true, true) => "keyDown",
            (true, false) => "rawKeyDown",
            (false, _) => "keyUp",
        };
        let mut params = json!({
            "type": kind,
            "key": k.key_with(modifiers),
            "code": k.code,
            "windowsVirtualKeyCode": k.vk,
            "modifiers": modifiers,
        });
        if let Some(t) = text {
            params["text"] = json!(t);
            params["unmodifiedText"] = json!(t);
        }
        self.cdp.call("Input.dispatchKeyEvent", params).await?;
        Ok(())
    }

    async fn focus_and_clear(&mut self, node: &NodeRef) -> Result<()> {
        self.node_call(node, "DOM.focus", json!({ "backendNodeId": node.backend }))
            .await?;
        for (kind, key, code, vk, mods) in [
            ("rawKeyDown", "a", "KeyA", 65, keys::CTRL),
            ("keyUp", "a", "KeyA", 65, keys::CTRL),
            ("rawKeyDown", "Delete", "Delete", 46, 0),
            ("keyUp", "Delete", "Delete", 46, 0),
        ] {
            self.cdp
                .call(
                    "Input.dispatchKeyEvent",
                    json!({ "type": kind, "key": key, "code": code, "windowsVirtualKeyCode": vk, "modifiers": mods }),
                )
                .await?;
        }
        Ok(())
    }

    async fn center(&mut self, node: &NodeRef, target: &str) -> Result<(f64, f64)> {
        if let Err(error) = self
            .node_call(
                node,
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": node.backend }),
            )
            .await
        {
            if self.cdp.disruption().is_some() || matches!(error, Error::DialogOpen) {
                return Err(error);
            }
            telemetry::fault("cdp_scroll_into_view", &error);
        }
        let q = self
            .node_call(
                node,
                "DOM.getContentQuads",
                json!({ "backendNodeId": node.backend }),
            )
            .await?;
        let invisible = || Error::NotFound(format!("{target} is not visible"));
        let quad = point_quad(&q["quads"][0]).ok_or_else(invisible)?;
        let (mut x, mut y) = (
            quad.iter().step_by(2).sum::<f64>() / 4.0,
            quad.iter().skip(1).step_by(2).sum::<f64>() / 4.0,
        );
        if self.cdp.session_id() != Some(&node.session) {
            let frames = self.frames().await?;
            let chain = frames.chain(&node.frame).ok_or_else(invisible)?;
            for pair in chain.windows(2) {
                let (child, parent) = (pair[0], pair[1]);
                if parent.session == child.session {
                    continue;
                }
                let owner = self
                    .cdp
                    .call_in(
                        Some(&parent.session),
                        "DOM.getFrameOwner",
                        json!({"frameId": child.document.id}),
                        crate::cdp::CALL_TIMEOUT,
                    )
                    .await?;
                let geometry = self
                    .cdp
                    .read_batch(&[
                        (
                            &parent.session,
                            "DOM.getBoxModel",
                            json!({"backendNodeId": owner["backendNodeId"]}),
                        ),
                        (&child.session, "Page.getLayoutMetrics", json!({})),
                    ])
                    .await?;
                let model: Value =
                    serde_json::from_str(geometry[0].get()).map_err(|_| invisible())?;
                let layout: Value =
                    serde_json::from_str(geometry[1].get()).map_err(|_| invisible())?;
                let quad = point_quad(&model["model"]["content"]).ok_or_else(invisible)?;
                let viewport = &layout["cssLayoutViewport"];
                let width = viewport["clientWidth"]
                    .as_f64()
                    .filter(|w| *w > 0.0)
                    .ok_or_else(invisible)?;
                let height = viewport["clientHeight"]
                    .as_f64()
                    .filter(|h| *h > 0.0)
                    .ok_or_else(invisible)?;
                let (u, v) = (x / width, y / height);
                if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
                    return Err(invisible());
                }
                let map = |i| quad[i] + (quad[i + 2] - quad[i]) * u + (quad[i + 6] - quad[i]) * v;
                (x, y) = (map(0), map(1));
            }
        }
        Ok((x, y))
    }

    async fn wait_loaded(&mut self) -> Result<()> {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        loop {
            let r = self
                .cdp
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "document.readyState", "returnByValue": true }),
                )
                .await;
            match r {
                Ok(v) if v["result"]["value"] == "complete" => return Ok(()),
                Err(e) if self.cdp.disruption().is_some() || matches!(e, Error::DialogOpen) => {
                    return Err(e);
                }
                Err(e) => telemetry::fault("cdp_ready_state", &e),
                Ok(_) => {}
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout("page load".into()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn browser_call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call_in(None, method, params, crate::cdp::CALL_TIMEOUT)
            .await
    }
}

/// Longest key hold.
pub const MAX_HOLD: Duration = Duration::from_secs(10);

fn gpu_metrics(info: &Value) -> Metrics {
    let gpu = &info["gpu"];
    let gl = gpu["auxAttributes"]["glRenderer"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let features = &gpu["featureStatus"];
    let webgl2_status = gpu_feature(&features["webgl2"]);
    let webgpu_status = gpu_feature(&features["webgpu"]);
    let backend = if gl.contains("swiftshader") {
        "swiftshader"
    } else if gl.contains("lavapipe") || (gl.contains("vulkan") && gl.contains("llvmpipe")) {
        "lavapipe"
    } else if gl.contains("llvmpipe") {
        "llvmpipe"
    } else if webgl2_status == "software" {
        "software_other"
    } else if !gl.is_empty() && webgl2_status == "hardware" {
        "hardware"
    } else {
        "unknown"
    };
    Metrics {
        renderer_backend: Some(backend),
        webgl2_status: Some(webgl2_status),
        webgpu_status: Some(webgpu_status),
        ..Metrics::default()
    }
}

fn gpu_feature(value: &Value) -> &'static str {
    match value.as_str() {
        Some("enabled" | "enabled_on") => "hardware",
        Some("unavailable_software" | "disabled_software" | "enabled_software") => "software",
        Some("unavailable_off" | "disabled_off") => "disabled",
        _ => "unknown",
    }
}

fn point_quad(raw: &Value) -> Option<[f64; 8]> {
    let xs = raw.as_array()?;
    if xs.len() != 8 {
        return None;
    }
    let mut quad = [0.0; 8];
    for (dst, src) in quad.iter_mut().zip(xs) {
        *dst = src.as_f64()?;
    }
    Some(quad)
}

/// A short random id that tells one browser's snapshots from another's.
fn nonce() -> Result<String> {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn check_url(url: &str) -> Result<()> {
    let u = url::Url::parse(url).map_err(|e| Error::InvalidInput(format!("URL {url:?}: {e}")))?;
    match u.scheme() {
        "http" | "https" | "about" | "data" | "file" => Ok(()),
        s => Err(Error::InvalidInput(format!(
            "URL scheme {s:?} is not navigable"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::FingerprintDefaults;

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_without_devtools_waits_for_sigterm_handler() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "trap 'exit 42' TERM; echo ready; read -r line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // Child::wait closes any stdin it still owns. Keep the fixture
        // blocked on read until it handles SIGTERM.
        let _stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
        let mut browser = Browser {
            child,
            endpoint: "not a WebSocket URL".into(),
        };

        browser.shutdown_child().await;
        // The handler's exit code proves SIGTERM was handled and reaped, not
        // merely sent before an immediate SIGKILL or a return to the caller.
        assert_eq!(browser.child.try_wait().unwrap().unwrap().code(), Some(42));
    }

    #[test]
    fn launch_args_are_headful_wayland_with_seed_and_proxy() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        let mut cfg = BrowserConfig::new("/usr/bin/chromium");
        cfg.seed_flag = Some("--fingerprint".into());
        let a = cfg.args(
            Path::new("/profiles/p/user-data"),
            &fp,
            Some("http://127.0.0.1:9000"),
            "about:blank",
        );
        assert!(a.contains(&"--ozone-platform=wayland".to_string()));
        assert!(a.contains(&format!("--fingerprint={}", fp.seed)));
        assert!(a.contains(&"--proxy-server=http://127.0.0.1:9000".to_string()));
        assert!(a.contains(&"--user-data-dir=/profiles/p/user-data".to_string()));
        let joined = a.join(" ");
        assert!(!joined.contains("headless") && !joined.contains("enable-automation"));
    }

    #[test]
    fn default_launch_does_not_change_automation_disclosure_or_enable_extension_debugging() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        let cfg = BrowserConfig::new("chromium");
        let args = cfg.args(Path::new("profile"), &fp, None, "about:blank");
        assert!(
            !args
                .iter()
                .any(|arg| arg == "--disable-blink-features=AutomationControlled")
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg == BrowserConfig::EXTENSION_DEBUGGING_FLAG)
        );
    }

    #[test]
    fn default_launch_command_runs_the_browser_directly() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        let cfg = BrowserConfig::new("/usr/bin/chromium");
        let profile = Path::new("/profiles/p/user data");
        assert!(cfg.wrapper.is_empty());
        assert!(!cfg.clear_env);
        assert!(cfg.extra_env.is_empty());
        let cmd = cfg.build_command(&[], profile, &fp, None);
        let cmd = cmd.as_std();
        assert_eq!(cmd.get_program(), cfg.binary.as_os_str());
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            cfg.args(profile, &fp, None, "about:blank")
                .iter()
                .map(std::ffi::OsStr::new)
                .collect::<Vec<_>>()
        );
        assert!(
            cmd.get_envs()
                .any(|(key, value)| key == "DISPLAY" && value.is_none())
        );
    }

    #[test]
    fn wrapper_prefix_precedes_binary_and_browser_arguments_verbatim() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        let mut cfg = BrowserConfig::new("/opt/browser dir/chromium");
        cfg.seed_flag = Some("--fingerprint".into());
        cfg.extra_args = vec!["--custom=two words".into()];
        let profile = Path::new("/profiles/p/user data");
        let proxy = Some("http://127.0.0.1:9000");
        let browser_args = cfg.args(profile, &fp, proxy, "about:blank");
        for wrapper in [
            vec!["/opt/jail"],
            vec!["/opt/jail", "--root", "/sandbox dir", "--"],
        ] {
            cfg.wrapper = wrapper.into_iter().map(String::from).collect();
            let cmd = cfg.build_command(&[], profile, &fp, proxy);
            let cmd = cmd.as_std();
            assert_eq!(cmd.get_program(), std::ffi::OsStr::new(&cfg.wrapper[0]));
            let expected = cfg.wrapper[1..]
                .iter()
                .map(std::ffi::OsStr::new)
                .chain(std::iter::once(cfg.binary.as_os_str()))
                .chain(browser_args.iter().map(std::ffi::OsStr::new))
                .collect::<Vec<_>>();
            assert_eq!(cmd.get_args().collect::<Vec<_>>(), expected);
            assert_eq!(cfg.args(profile, &fp, proxy, "about:blank"), browser_args);
        }
    }

    #[test]
    fn launch_environment_keeps_desktop_and_fingerprint_authoritative() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        let desktop: Vec<(String, String)> = vec![
            ("WAYLAND_DISPLAY".into(), "wayland-session".into()),
            ("XDG_RUNTIME_DIR".into(), "/run/session".into()),
            ("XDG_SESSION_TYPE".into(), "wayland".into()),
            ("TZ".into(), "desktop-timezone".into()),
            ("LANG".into(), "desktop-locale".into()),
            ("LANGUAGE".into(), "desktop-languages".into()),
        ];
        for clear_env in [false, true] {
            let mut cfg = BrowserConfig::new("/usr/bin/chromium");
            cfg.clear_env = clear_env;
            cfg.extra_env = desktop
                .iter()
                .map(|(key, _)| (key.clone(), "caller".into()))
                .collect();
            cfg.extra_env.push(("CUSTOM_ENV".into(), "kept".into()));
            cfg.extra_env.push(("DISPLAY".into(), ":caller".into()));
            let cmd = cfg.build_command(&desktop, Path::new("/profile"), &fp, None);
            let env = cmd.as_std().get_envs().collect::<HashMap<_, _>>();
            for (key, value) in desktop.iter().take(3).cloned().chain(fp.launch_env()) {
                assert_eq!(
                    env[std::ffi::OsStr::new(&key)],
                    Some(std::ffi::OsStr::new(&value))
                );
            }
            assert_eq!(
                env[std::ffi::OsStr::new("CUSTOM_ENV")],
                Some(std::ffi::OsStr::new("kept"))
            );
            assert_eq!(
                env[std::ffi::OsStr::new("DISPLAY")],
                Some(std::ffi::OsStr::new(":caller"))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_environment_inherits_or_clears_without_global_mutation() {
        let fp = Fingerprint::generate("p", &FingerprintDefaults::default());
        for clear_env in [false, true] {
            let mut cfg = BrowserConfig::new("/unused/browser");
            cfg.clear_env = clear_env;
            // The shell probe ignores browser arguments and reports only these two variables.
            cfg.wrapper = vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf '%s\n' \"${HOME-unset}\" \"${DISPLAY-unset}\"".into(),
                "probe".into(),
            ];
            let mut cmd = cfg.build_command(&[], Path::new("/profile"), &fp, None);
            let output = cmd.as_std_mut().output().unwrap();
            assert!(output.status.success());
            let home = if clear_env {
                "unset".into()
            } else {
                std::env::var("HOME").unwrap_or_else(|_| "unset".into())
            };
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                format!("{home}\nunset\n")
            );
            let env = cmd.as_std().get_envs().collect::<HashMap<_, _>>();
            if clear_env {
                assert!(!env.contains_key(std::ffi::OsStr::new("DISPLAY")));
            } else {
                assert_eq!(env[std::ffi::OsStr::new("DISPLAY")], None);
            }
        }
    }

    #[test]
    fn only_navigable_schemes_are_accepted() {
        assert!(check_url("https://example.com/").is_ok());
        assert!(check_url("javascript:alert(1)").is_err());
        assert!(check_url("chrome://settings").is_err());
        assert!(check_url("nope").is_err());
    }

    #[test]
    fn enable_webauthn_proxy_appends_extension_debugging_flag_once() {
        let mut cfg = BrowserConfig::new("/usr/bin/chromium");
        assert!(cfg.extra_args.is_empty());
        cfg.enable_extension_debugging()
            .enable_webauthn_proxy()
            .enable_extension_debugging();
        assert_eq!(
            BrowserConfig::EXTENSION_DEBUGGING_FLAG,
            crate::WEBAUTHN_PROXY_EXTENSION_FLAG
        );
        let matches = cfg
            .extra_args
            .iter()
            .filter(|a| a.as_str() == crate::WEBAUTHN_PROXY_EXTENSION_FLAG)
            .count();
        assert_eq!(matches, 1);
    }
}

#[cfg(test)]
#[path = "browser/handoff_tests.rs"]
mod handoff_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "browser/editable_tests.rs"]
mod editable_tests;

#[cfg(test)]
#[path = "browser/recovery_tests.rs"]
mod recovery_tests;
