//! Chrome DevTools Protocol client over one WebSocket.
//!
//! Minimal core: connect to a browser- or page-level endpoint and issue
//! commands; events that arrive while waiting for a reply are buffered and
//! readable through [`Cdp::next_event`].

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json, value::RawValue};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::error::{Error, Result};

/// Default wait for one command's reply.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Browser-provided metadata for a JavaScript modal. Text is untrusted page data.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub struct JavaScriptDialog {
    /// Chromium dialog type (alert, confirm, prompt, or beforeunload).
    #[serde(rename = "type")]
    pub kind: String,
    /// Text displayed by the dialog.
    pub message: String,
    /// Initial value for a prompt (empty for other dialog types).
    #[serde(default, alias = "defaultPrompt")]
    pub default_prompt: String,
    /// URL of the document that opened the dialog.
    pub url: String,
    /// Whether the browser has its own handler for this dialog.
    #[serde(alias = "hasBrowserHandler")]
    pub has_browser_handler: bool,
}

impl std::fmt::Debug for JavaScriptDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JavaScriptDialog").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disruption {
    Socket,
    Timeout,
    RendererCrash,
}

/// One CDP connection.
pub struct Cdp {
    endpoint: String,
    ws: Option<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    next_id: u64,
    session_id: Option<String>,
    events: VecDeque<Value>,
    sessions: HashMap<String, String>,
    dialogs: HashMap<String, JavaScriptDialog>,
    iframe_sessions: HashMap<String, String>,
    disruption: Option<Disruption>,
    dropped_events: u64,
}

impl std::fmt::Debug for Cdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cdp")
            .field("session_id", &self.session_id)
            .field("healthy", &self.is_healthy())
            .finish_non_exhaustive()
    }
}

impl Cdp {
    /// Connect to a `ws://` endpoint.
    pub async fn connect(endpoint: &str) -> Result<Self> {
        Self::connect_bounded(endpoint, None).await
    }

    pub(crate) async fn connect_bounded(
        endpoint: &str,
        max_message: Option<usize>,
    ) -> Result<Self> {
        let config = max_message.map(|limit| {
            WebSocketConfig::default()
                .max_message_size(Some(limit))
                .max_frame_size(Some(limit))
        });
        let (ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(endpoint, config, false),
        )
        .await
        .map_err(|_| Error::Timeout("CDP connect".into()))?
        .map_err(|e| Error::protocol(format!("CDP connect: {e}")))?;
        Ok(Self::with_socket(endpoint.to_owned(), Some(ws)))
    }

    fn with_socket(
        endpoint: String,
        ws: Option<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    ) -> Self {
        Self {
            endpoint,
            ws,
            next_id: 0,
            session_id: None,
            events: VecDeque::new(),
            sessions: HashMap::new(),
            dialogs: HashMap::new(),
            iframe_sessions: HashMap::new(),
            disruption: None,
            dropped_events: 0,
        }
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.ws.is_some()
    }

    /// Disable all automation target sessions, including child frames, and
    /// then close the browser connection. No renderer command is required.
    pub(crate) async fn disconnect(&mut self) {
        // On cancellation the old socket is still dropped and self is reconnectable.
        let offline = Self::with_socket(self.endpoint.clone(), None);
        let mut connection = std::mem::replace(self, offline);
        let sessions: Vec<_> = connection.sessions.values().cloned().collect();
        for session in sessions {
            if let Err(error) = connection
                .call_in(
                    None,
                    "Target.detachFromTarget",
                    json!({"sessionId": session}),
                    Duration::from_secs(2),
                )
                .await
            {
                crate::telemetry::fault("cdp_detach_for_handoff", &error);
                break; // The connection's closure removes any remaining sessions.
            }
        }
    }

    /// Whether the socket is still usable.
    pub fn is_healthy(&self) -> bool {
        self.is_connected() && self.disruption != Some(Disruption::Socket)
    }

    pub(crate) fn disruption(&self) -> Option<Disruption> {
        self.disruption
    }

    pub(crate) fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    fn enqueue(&mut self, event: Value) {
        const MAX_EVENTS: usize = 1024;
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
            self.dropped_events = self.dropped_events.saturating_add(1);
            let mut receipt = crate::telemetry::Event::new("cdp_event_queue");
            receipt.mark("event_queue_full");
            receipt.complete(
                "error",
                Some("cdp_event_overflow"),
                None,
                crate::telemetry::Metrics {
                    cdp_event_drops: Some(self.dropped_events),
                    ..Default::default()
                },
            );
        }
        self.events.push_back(event);
    }

    /// Flat session commands go to (set by [`Cdp::attach`]).
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Send one command and wait for its reply's `result`.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let session = self.session_id.clone();
        self.call_in(session.as_deref(), method, params, CALL_TIMEOUT)
            .await
    }

    /// Send one command on an explicit flat session (`None` = browser).
    pub async fn call_in(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let private = method.starts_with("WebAuthn.") || method == "Page.handleJavaScriptDialog";
        let blocked = |cdp: &Self| {
            method != "Page.handleJavaScriptDialog"
                && session_id.is_some_and(|id| cdp.dialogs.contains_key(id))
        };
        if session_id.is_some() && method != "Page.handleJavaScriptDialog" {
            self.drain_events().await?;
            if blocked(self) {
                return Err(Error::DialogOpen);
            }
        }
        let id = self.send_command(session_id, method, params).await?;
        let wait = async {
            loop {
                let v = self.read_one().await.map_err(|e| {
                    if private {
                        Error::protocol(format!("{method}: could not read reply"))
                    } else {
                        e
                    }
                })?;
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    if let Some(err) = v.get("error") {
                        if method == "Page.handleJavaScriptDialog"
                            && err["code"] == -32602
                            && err["message"] == "No dialog is showing"
                        {
                            if let Some(id) = session_id {
                                self.dialogs.remove(id);
                            }
                            return Err(Error::NoActiveDialog);
                        }
                        if private {
                            // A backend may echo command arguments in diagnostic text.
                            let code = err["code"].as_i64().unwrap_or_default();
                            return Err(Error::protocol(format!("{method}: CDP error ({code})")));
                        }
                        let text = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("error");
                        return Err(Error::protocol(format!("{method}: {text}")));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                if v.get("method").is_some() {
                    self.enqueue(v);
                }
                if blocked(self) {
                    return Err(Error::DialogOpen);
                }
            }
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(result) => result,
            Err(_) => {
                if self.disruption.is_none() {
                    self.disruption = Some(Disruption::Timeout);
                }
                Err(Error::Timeout(format!("{method} reply")))
            }
        }
    }

    pub(crate) fn has_session(&self, id: &str) -> bool {
        self.iframe_sessions.contains_key(id) || self.sessions.values().any(|s| s == id)
    }

    pub(crate) fn iframe_sessions(&self) -> &HashMap<String, String> {
        &self.iframe_sessions
    }

    /// Pipeline read-only renderer commands. Skip unknown fields in large replies
    /// without building an intermediate JSON DOM. Keep regular event and modal handling.
    pub(crate) async fn read_batch(
        &mut self,
        requests: &[(&str, &str, Value)],
    ) -> Result<Vec<Box<RawValue>>> {
        #[derive(serde::Deserialize)]
        struct Reply<'a> {
            id: Option<u64>,
            #[serde(borrow)]
            result: Option<&'a RawValue>,
            error: Option<Value>,
        }
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        self.drain_events().await?;
        let blocked = |cdp: &Self| {
            cdp.pending_dialog().is_some()
                || requests
                    .iter()
                    .any(|(s, _, _)| cdp.dialogs.contains_key(*s))
        };
        if blocked(self) {
            return Err(Error::DialogOpen);
        }
        let mut pending = HashMap::new();
        for (index, (session, method, params)) in requests.iter().enumerate() {
            let id = self
                .send_command(Some(session), method, params.clone())
                .await?;
            pending.insert(id, index);
        }
        let wait = async {
            let mut replies = vec![None; requests.len()];
            while !pending.is_empty() {
                let text = self.read_text().await?;
                let reply: Reply<'_> = serde_json::from_str(&text)
                    .map_err(|_| Error::protocol("invalid CDP batch reply"))?;
                if let Some(id) = reply.id {
                    if let Some(index) = pending.remove(&id) {
                        if let Some(error) = reply.error {
                            let message = error["message"].as_str().unwrap_or("error");
                            return Err(Error::protocol(format!(
                                "{}: {message}",
                                requests[index].1
                            )));
                        }
                        replies[index] = reply.result.map(ToOwned::to_owned);
                    }
                } else {
                    let event = self.observe_text(&text)?;
                    if event.get("method").is_some() {
                        self.enqueue(event);
                    }
                    if blocked(self) {
                        return Err(Error::DialogOpen);
                    }
                }
            }
            replies
                .into_iter()
                .map(|r| r.ok_or_else(|| Error::protocol("CDP batch result missing")))
                .collect()
        };
        match tokio::time::timeout(CALL_TIMEOUT, wait).await {
            Ok(result) => result,
            Err(_) => {
                if self.disruption.is_none() {
                    self.disruption = Some(Disruption::Timeout);
                }
                Err(Error::Timeout("CDP renderer batch".into()))
            }
        }
    }

    /// Send without awaiting the reply, for a dedicated session whose events
    /// must be handled before the command can finish.
    pub(crate) async fn send_command(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<u64> {
        let private = method.starts_with("WebAuthn.") || method == "Page.handleJavaScriptDialog";
        self.next_id += 1;
        let id = self.next_id;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session_id {
            msg["sessionId"] = json!(s);
        }
        let sending = tokio::time::timeout(
            CALL_TIMEOUT,
            self.ws
                .as_mut()
                .ok_or(Error::Closed)?
                .send(Message::Text(msg.to_string().into())),
        )
        .await;
        let sending = match sending {
            Ok(result) => result,
            Err(_) => {
                self.disruption = Some(Disruption::Socket);
                return Err(Error::Timeout("CDP socket send".into()));
            }
        };
        if let Err(e) = sending {
            self.disruption = Some(Disruption::Socket);
            return Err(if private {
                Error::protocol(format!("{method}: send failed"))
            } else {
                Error::protocol(format!("{method}: send failed: {e}"))
            });
        }
        Ok(id)
    }

    /// Read buffered events or a raw reply to a command sent without waiting.
    pub(crate) async fn next_message(&mut self) -> Result<Value> {
        match self.events.pop_front() {
            Some(event) => Ok(event),
            None => self.read_one().await,
        }
    }

    /// Next event (buffered first), waiting up to `timeout`.
    /// Private keys are omitted from WebAuthn credential events.
    pub async fn next_event(&mut self, timeout: Duration) -> Result<Option<Value>> {
        if let Some(v) = self.events.pop_front() {
            return Ok(Some(v));
        }
        match tokio::time::timeout(timeout, async {
            loop {
                let v = self.read_one().await?;
                if v.get("method").is_some() {
                    return Ok::<_, Error>(v);
                }
            }
        })
        .await
        {
            Ok(r) => r.map(Some),
            Err(_) => Ok(None),
        }
    }

    /// Consume the matching destruction event without discarding unrelated
    /// events. Target discovery must be enabled before requesting the close.
    pub async fn wait_target_destroyed(
        &mut self,
        target_id: &str,
        timeout: Duration,
    ) -> Result<()> {
        let matches = |v: &Value| {
            v["method"] == "Target.targetDestroyed" && v["params"]["targetId"] == target_id
        };
        if let Some(index) = self.events.iter().position(matches) {
            self.events.remove(index);
            return Ok(());
        }
        tokio::time::timeout(timeout, async {
            loop {
                let event = self.read_one().await?;
                if matches(&event) {
                    return Ok(());
                }
                if event.get("method").is_some() {
                    self.enqueue(event);
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout("target destruction".into()))?
    }

    /// Attach to a page target with a flat session; later [`Cdp::call`]s go to it.
    pub async fn attach(&mut self, target_id: &str) -> Result<String> {
        // Keep the original session: enabling Page again does not replay a modal.
        if self.sessions.contains_key(target_id) {
            self.drain_events().await?;
        }
        if let Some(sid) = self.sessions.get(target_id) {
            self.session_id = Some(sid.clone());
            return Ok(sid.clone());
        }
        let r = self
            .call_in(
                None,
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
                CALL_TIMEOUT,
            )
            .await?;
        let sid = r
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::protocol("attachToTarget returned no sessionId"))?
            .to_string();
        self.session_id = Some(sid.clone());
        self.sessions.insert(target_id.to_owned(), sid.clone());
        Ok(sid)
    }

    /// Detach from the current page session (commands go to the browser).
    pub fn detach(&mut self) {
        self.session_id = None;
    }

    /// Page targets, as returned by `Target.getTargets`.
    pub async fn pages(&mut self) -> Result<Vec<Value>> {
        let r = self
            .call_in(None, "Target.getTargets", json!({}), CALL_TIMEOUT)
            .await?;
        Ok(r.get("targetInfos")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Consume immediately readable frames without dropping unrelated events.
    pub(crate) async fn drain_events(&mut self) -> Result<()> {
        for _ in 0..1024 {
            let Ok(frame) = tokio::time::timeout(Duration::ZERO, self.read_one()).await else {
                return Ok(());
            };
            let frame = frame?;
            if frame.get("method").is_some() {
                self.enqueue(frame);
            }
        }
        Err(Error::protocol("CDP event backlog"))
    }

    /// Pending JavaScript dialog in the current flat session, if observed.
    pub fn pending_dialog(&self) -> Option<&JavaScriptDialog> {
        self.dialogs.get(self.session_id.as_deref()?)
    }

    /// Wait for a modal in the active session while retaining unrelated events.
    pub async fn wait_dialog(&mut self) -> Result<()> {
        self.drain_events().await?;
        while self.pending_dialog().is_none() {
            let frame = self.read_one().await?;
            if frame.get("method").is_some() {
                self.enqueue(frame);
            }
        }
        Ok(())
    }

    /// Handle the pending dialog in the current flat session. Never retries.
    pub async fn handle_dialog(&mut self, accept: bool, prompt_text: Option<&str>) -> Result<()> {
        self.drain_events().await?;
        let Some(dialog) = self.pending_dialog() else {
            return Err(Error::NoActiveDialog);
        };
        let mut params = json!({"accept": accept});
        if let Some(text) = prompt_text.filter(|_| accept && dialog.kind == "prompt") {
            params["promptText"] = json!(text);
        }
        self.call("Page.handleJavaScriptDialog", params).await?;
        // Chromium emits javascriptDialogClosed before acknowledging the handle.
        // Do not clear here: a follow-up dialog can already have opened.
        Ok(())
    }

    fn observe_dialog(&mut self, event: &Value) -> bool {
        match event["method"].as_str() {
            Some("Page.javascriptDialogOpening") => {
                if let Some(session) = event["sessionId"].as_str()
                    && let Ok(dialog) = serde_json::from_value(event["params"].clone())
                {
                    self.dialogs.insert(session.to_owned(), dialog);
                }
            }
            Some("Page.javascriptDialogClosed") => {
                if let Some(session) = event["sessionId"].as_str() {
                    self.dialogs.remove(session);
                }
            }
            Some("Target.detachedFromTarget") => {
                if let Some(session) = event["params"]["sessionId"].as_str() {
                    self.dialogs.remove(session);
                    self.sessions.retain(|_, id| id != session);
                }
                return false;
            }
            _ => return false,
        }
        true
    }

    async fn read_one(&mut self) -> Result<Value> {
        let text = self.read_text().await?;
        self.observe_text(&text)
    }

    fn observe_text(&mut self, text: &str) -> Result<Value> {
        let mut value: Value = serde_json::from_str(text)
            .map_err(|e| Error::protocol(format!("bad CDP frame: {e}")))?;
        let p = &value["params"];
        match value["method"].as_str() {
            Some("Inspector.targetCrashed")
                if self
                    .session_id
                    .as_deref()
                    .is_some_and(|id| value["sessionId"] == id) =>
            {
                self.disruption = Some(Disruption::RendererCrash);
                return Err(Error::Process("active renderer crashed".into()));
            }
            Some("Target.targetCrashed")
                if self
                    .session_id
                    .as_deref()
                    .and_then(|id| self.sessions.iter().find(|(_, s)| *s == id))
                    .is_some_and(|(target, _)| p["targetId"] == target.as_str()) =>
            {
                self.disruption = Some(Disruption::RendererCrash);
                return Err(Error::Process("active renderer crashed".into()));
            }
            Some("Target.attachedToTarget") if p["targetInfo"]["type"] == "iframe" => {
                if let (Some(child), Some(parent)) =
                    (p["sessionId"].as_str(), value["sessionId"].as_str())
                {
                    self.iframe_sessions.insert(child.into(), parent.into());
                }
            }
            Some("Target.detachedFromTarget") => {
                if let Some(id) = p["sessionId"].as_str() {
                    self.iframe_sessions.remove(id);
                }
            }
            _ => {}
        }
        // WebAuthn emits key-bearing credential events even during ordinary
        // page evaluations. Export keys only through explicit command replies.
        if value["method"]
            .as_str()
            .is_some_and(|m| m.starts_with("WebAuthn."))
            && let Some(credential) = value
                .get_mut("params")
                .and_then(|params| params.get_mut("credential"))
                .and_then(Value::as_object_mut)
        {
            credential.remove("privateKey");
            credential.remove("cmtgKeys");
        }
        // Never queue dialog payloads (including Closed.userInput).
        if self.observe_dialog(&value) {
            return Ok(Value::Null);
        }
        Ok(value)
    }

    async fn read_text(&mut self) -> Result<tokio_tungstenite::tungstenite::Utf8Bytes> {
        loop {
            match self.ws.as_mut().ok_or(Error::Closed)?.next().await {
                Some(Ok(Message::Text(t))) => return Ok(t),
                Some(Ok(Message::Close(_))) | None => {
                    self.disruption = Some(Disruption::Socket);
                    return Err(Error::protocol("CDP socket closed"));
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    self.disruption = Some(Disruption::Socket);
                    return Err(Error::protocol(format!("CDP socket: {e}")));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn destruction_wait_matches_identity_and_preserves_other_events() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            for event in [
                json!({"method":"Target.targetDestroyed","params":{"targetId":"other"}}),
                json!({"method":"Page.frameNavigated","params":{}}),
                json!({"method":"Target.targetDestroyed","params":{"targetId":"closed"}}),
            ] {
                ws.send(Message::Text(event.to_string().into()))
                    .await
                    .unwrap();
            }
            // Keep the transport alive until the client is done.
            while ws.next().await.is_some() {}
        });
        let mut cdp = Cdp::connect(&format!("ws://{address}")).await.unwrap();
        cdp.wait_target_destroyed("closed", Duration::from_secs(1))
            .await
            .unwrap();
        let first = cdp.next_event(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(first["params"]["targetId"], "other");
        assert_eq!(
            cdp.next_event(Duration::ZERO).await.unwrap().unwrap()["method"],
            "Page.frameNavigated"
        );
        cdp.events
            .push_back(json!({"method":"Target.targetDestroyed","params":{"targetId":"buffered"}}));
        cdp.wait_target_destroyed("buffered", Duration::ZERO)
            .await
            .unwrap();
        assert!(matches!(
            cdp.wait_target_destroyed("absent", Duration::from_millis(10))
                .await,
            Err(Error::Timeout(_))
        ));
        assert!(cdp.is_healthy());
        drop(cdp);
        server.abort();
    }

    #[test]
    fn websocket_payload_logging_is_disabled_at_compile_time() {
        assert!(log::STATIC_MAX_LEVEL <= log::LevelFilter::Info);
    }

    #[tokio::test]
    async fn webauthn_command_errors_and_buffered_events_do_not_expose_keys() {
        let synthetic_key = "AQIDBA==";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let command = ws.next().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "WebAuthn.addCredential");
            assert_eq!(request["sessionId"], "page-session");
            for frame in [
                json!({"method":"WebAuthn.credentialAdded","sessionId":"page-session","params":{
                    "authenticatorId":"auth", "credential":{"credentialId":"AQ==", "privateKey":synthetic_key,"cmtgKeys":[synthetic_key]}
                }}),
                json!({"id":request["id"],"sessionId":"page-session","error":{
                    "code":-32602,"message":format!("invalid key: {synthetic_key}"),"data":synthetic_key
                }}),
            ] {
                ws.send(Message::Text(frame.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let mut cdp = Cdp::connect(&format!("ws://{address}")).await.unwrap();
        let error = cdp
            .call_in(
                Some("page-session"),
                "WebAuthn.addCredential",
                json!({
                    "authenticatorId":"auth","credential":{"privateKey":synthetic_key}
                }),
                CALL_TIMEOUT,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "browser protocol: WebAuthn.addCredential: CDP error (-32602)"
        );
        assert!(!format!("{error:?}").contains(synthetic_key));
        let event = cdp.next_event(Duration::ZERO).await.unwrap().unwrap();
        assert_eq!(
            event["params"]["credential"],
            json!({"credentialId":"AQ=="})
        );
        assert!(!format!("{cdp:?}").contains(synthetic_key));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn destruction_wait_propagates_transport_loss() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.close(None).await.unwrap();
        });
        let mut cdp = Cdp::connect(&format!("ws://{address}")).await.unwrap();
        assert!(matches!(
            cdp.wait_target_destroyed("closed", Duration::from_secs(1))
                .await,
            Err(Error::Protocol(_))
        ));
        assert!(!cdp.is_healthy());
        server.await.unwrap();
    }
}

#[cfg(test)]
mod dialog_tests;
