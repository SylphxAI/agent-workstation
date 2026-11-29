//! A bounded GET on a disposable target, with no remote document commit.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use crate::cdp::Cdp;
use crate::error::{Error, Result};

const CHUNK: usize = 32 * 1024;
const CLEANUP: Duration = Duration::from_secs(2);

/// A bounded HTTP response fetched using the browser profile's credentials.
pub struct InContextFetchResponse {
    /// URL of the terminal response, after redirects.
    pub final_url: String,
    /// HTTP status of the terminal response (including 4xx and 5xx).
    pub status: u16,
    /// Value of the Content-Type header, when provided.
    pub content_type: Option<String>,
    /// Response bytes. No cookie headers are exposed.
    pub body: Vec<u8>,
}

impl std::fmt::Debug for InContextFetchResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InContextFetchResponse")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

fn refused() -> Error {
    Error::Refused("in-context fetch URL is not allowed".into())
}

fn too_large() -> Error {
    Error::Refused("in-context fetch exceeds max_bytes".into())
}

fn validate(url: &Url, hosts: &[&str], require_https: bool) -> Result<()> {
    let host = url.host_str().ok_or_else(refused)?;
    let exact = hosts.iter().any(|entry| entry.eq_ignore_ascii_case(host));
    let allowed = match url.scheme() {
        "https" => {
            exact
                || hosts.iter().any(|entry| {
                    entry.strip_prefix("*.").is_some_and(|suffix| {
                        !suffix.is_empty()
                            && host
                                .match_indices('.')
                                .any(|(i, _)| i != 0 && host[i + 1..].eq_ignore_ascii_case(suffix))
                    })
                })
        }
        "http" => !require_https && exact && matches!(host, "127.0.0.1" | "localhost"),
        _ => false,
    };
    if !allowed || !url.username().is_empty() || url.password().is_some() {
        return Err(refused());
    }
    Ok(())
}

pub(crate) async fn fetch(
    endpoint: &str,
    url: &str,
    hosts: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<InContextFetchResponse> {
    let mut url = Url::parse(url).map_err(|_| refused())?;
    validate(&url, hosts, false)?;
    url.set_fragment(None);
    tokio::time::timeout(timeout, async {
        // This connection owns the hidden target. Disconnect also cleans up
        // if creation is cancelled before the id is received.
        let cdp = Cdp::connect_bounded(endpoint, Some(256 * 1024)).await?;
        let mut target = Target::new(cdp, timeout).await?;
        let response = target.run(&url, hosts, max_bytes).await;
        target.close().await?;
        response
    })
    .await
    .map_err(|_| Error::Timeout("in-context fetch".into()))?
}

struct Target {
    cdp: Option<Cdp>,
    id: String,
    session: String,
    stream: Option<String>,
    timeout: Duration,
}

impl Target {
    async fn new(mut cdp: Cdp, timeout: Duration) -> Result<Self> {
        let created = cdp
            .call_in(
                None,
                "Target.createTarget",
                json!({
                    "url":"about:blank", "background":true, "hidden":true
                }),
                timeout,
            )
            .await?;
        let mut target = Self {
            cdp: Some(cdp),
            id: field(&created, "targetId")?.to_owned(),
            session: String::new(),
            stream: None,
            timeout,
        };
        let params = json!({"targetId":target.id,"flatten":true});
        let attached = target
            .cdp()
            .call_in(None, "Target.attachToTarget", params, timeout)
            .await?;
        target.session = field(&attached, "sessionId")?.to_owned();
        Ok(target)
    }

    fn cdp(&mut self) -> &mut Cdp {
        self.cdp.as_mut().expect("target connection available")
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .as_mut()
            .expect("target connection available")
            .call_in(Some(&self.session), method, params, self.timeout)
            .await
            // Backend diagnostics may echo arguments or response data.
            .map_err(|_| Error::protocol(format!("in-context fetch: {method} failed")))
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.cdp
            .as_mut()
            .expect("target connection available")
            .send_command(Some(&self.session), method, params)
            .await
            .map_err(|_| Error::protocol(format!("in-context fetch: {method} send failed")))
    }

    async fn close(&mut self) -> Result<()> {
        close(
            self.cdp.as_mut().expect("target connection available"),
            &self.id,
            &self.session,
            self.stream.as_deref(),
        )
        .await?;
        self.cdp.take();
        Ok(())
    }

    async fn run(
        &mut self,
        initial: &Url,
        hosts: &[&str],
        max_bytes: usize,
    ) -> Result<InContextFetchResponse> {
        self.call("Network.setBypassServiceWorker", json!({"bypass":true}))
            .await?;
        self.call("Network.setCacheDisabled", json!({"cacheDisabled":true}))
            .await?;
        self.call(
            "Fetch.enable",
            json!({"patterns":[
            {"urlPattern":"*","requestStage":"Request"},
            {"urlPattern":"*","requestStage":"Response"}
        ],"handleAuthRequests":true}),
        )
        .await?;

        // Fulfill the navigation locally. A real top-level response could
        // initiate Early Hints preloads outside the Fetch interceptor.
        let navigate = self
            .send("Page.navigate", json!({"url":initial.as_str()}))
            .await?;
        let mut bootstrap = false;
        let mut evaluate = None;
        let mut require_https = initial.scheme() == "https";
        loop {
            let msg = self
                .cdp()
                .next_message()
                .await
                .map_err(|_| invalid_response())?;
            if msg["id"].as_u64() == Some(navigate) {
                if !bootstrap
                    || msg.get("error").is_some()
                    || msg["result"].get("errorText").is_some()
                {
                    return Err(Error::protocol("in-context fetch bootstrap did not commit"));
                }
                let expression = format!(
                    "void fetch({}, {{credentials:'include',mode:'no-cors'}}).catch(() => {{}})",
                    json!(initial.as_str())
                );
                evaluate = Some(
                    self.send("Runtime.evaluate", json!({ "expression": expression }))
                        .await?,
                );
            }
            if let Some(id) = evaluate
                && msg["id"].as_u64() == Some(id)
                && (msg.get("error").is_some() || msg["result"].get("exceptionDetails").is_some())
            {
                return Err(Error::protocol("in-context fetch could not start"));
            }
            if msg["sessionId"] != self.session {
                continue;
            }
            let paused = &msg["params"];
            match msg["method"].as_str() {
                Some("Fetch.authRequired") => {
                    self.call(
                        "Fetch.continueWithAuth",
                        json!({
                            "requestId":field(paused,"requestId")?,
                            "authChallengeResponse":{"response":"CancelAuth"}
                        }),
                    )
                    .await?;
                    continue;
                }
                Some("Fetch.requestPaused") => {}
                _ => continue,
            }
            let id = field(paused, "requestId")?;
            let url = Url::parse(field(&paused["request"], "url")?).map_err(|_| refused());
            let url = match url.and_then(|url| {
                validate(&url, hosts, require_https)?;
                Ok(url)
            }) {
                Ok(url) => url,
                Err(error) => {
                    self.block(id).await?;
                    return Err(error);
                }
            };
            let response = paused.get("responseStatusCode").is_some()
                || paused.get("responseErrorReason").is_some();
            if !bootstrap && !response && &url == initial && paused["resourceType"] == "Document" {
                self.call("Fetch.fulfillRequest", json!({
                    "requestId":id,"responseCode":200,"responseHeaders":[
                        {"name":"Content-Type","value":"text/html; charset=utf-8"},
                        {"name":"Cache-Control","value":"no-store"},
                        {"name":"Content-Security-Policy","value":"default-src 'none'; connect-src http: https:"}
                    ],"body":""
                })).await?;
                bootstrap = true;
                continue;
            }
            if evaluate.is_none()
                || !matches!(paused["resourceType"].as_str(), Some("Fetch" | "XHR"))
                || paused["request"]["method"] != "GET"
            {
                self.block(id).await?;
                continue;
            }
            require_https |= url.scheme() == "https";
            if !response {
                self.call("Fetch.continueRequest", json!({"requestId":id}))
                    .await?;
                continue;
            }
            if paused.get("responseErrorReason").is_some() {
                self.block(id).await?;
                return Err(Error::protocol("in-context fetch network request failed"));
            }
            let status = paused["responseStatusCode"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| (100..=599).contains(n))
                .ok_or_else(invalid_response)?;
            let headers = paused["responseHeaders"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(location) = header(headers, "location").next()
            {
                // Check even if Chromium could reject the redirect before its request-stage event.
                if url
                    .join(location)
                    .ok()
                    .is_none_or(|next| validate(&next, hosts, require_https).is_err())
                {
                    self.block(id).await?;
                    return Err(refused());
                }
                self.call("Fetch.continueResponse", json!({"requestId":id}))
                    .await?;
                continue;
            }
            let body = if header(headers, "content-length").any(|length| {
                length.split(',').any(|value| {
                    value
                        .trim()
                        .parse::<usize>()
                        .map_or(true, |n| n > max_bytes)
                })
            }) {
                Err(too_large())
            } else if matches!(status, 204 | 205 | 304) {
                Ok(Vec::new())
            } else {
                self.read_body(id, max_bytes).await
            };
            self.block(id).await?;
            return Ok(InContextFetchResponse {
                final_url: url.into(),
                status,
                content_type: header(headers, "content-type").next().map(str::to_owned),
                body: body?,
            });
        }
    }

    async fn block(&mut self, id: &str) -> Result<()> {
        self.call(
            "Fetch.failRequest",
            json!({"requestId":id,"errorReason":"BlockedByClient"}),
        )
        .await?;
        Ok(())
    }

    async fn read_body(&mut self, id: &str, max_bytes: usize) -> Result<Vec<u8>> {
        // A length header does not bound a buffered body (e.g. compression).
        let result = self
            .call("Fetch.takeResponseBodyAsStream", json!({"requestId":id}))
            .await?;
        let stream = field(&result, "stream")?;
        self.stream = Some(stream.to_owned());
        let body = self.read_stream(stream, max_bytes).await;
        self.call("IO.close", json!({"handle":stream})).await?;
        self.stream = None;
        body
    }

    async fn read_stream(&mut self, stream: &str, max_bytes: usize) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        loop {
            let size = (max_bytes - body.len()).saturating_add(1).min(CHUNK);
            let reply = self
                .call("IO.read", json!({"handle":stream,"size":size}))
                .await?;
            let data = field(&reply, "data")?;
            let decoded;
            let bytes = if reply["base64Encoded"] == true {
                if data.len() > size.div_ceil(3) * 4 {
                    return Err(too_large());
                }
                decoded = STANDARD.decode(data).map_err(|_| invalid_response())?;
                decoded.as_slice()
            } else {
                data.as_bytes()
            };
            if bytes.len() > size || bytes.len() > max_bytes - body.len() {
                return Err(too_large());
            }
            body.extend_from_slice(bytes);
            match reply["eof"].as_bool() {
                Some(true) => return Ok(body),
                Some(false) if !bytes.is_empty() => {}
                _ => return Err(invalid_response()),
            }
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if let Some(mut cdp) = self.cdp.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let id = std::mem::take(&mut self.id);
            let session = std::mem::take(&mut self.session);
            let stream = self.stream.take();
            runtime.spawn(async move {
                let _ = close(&mut cdp, &id, &session, stream.as_deref()).await;
            });
        }
    }
}

async fn close(cdp: &mut Cdp, id: &str, session: &str, stream: Option<&str>) -> Result<()> {
    tokio::time::timeout(CLEANUP, async {
        if let Some(stream) = stream {
            let _ = cdp
                .send_command(Some(session), "IO.close", json!({"handle":stream}))
                .await;
        }
        let result = cdp
            .call_in(None, "Target.closeTarget", json!({"targetId":id}), CLEANUP)
            .await?;
        if result["success"] != true {
            return Err(Error::protocol("in-context fetch target was not closed"));
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::Timeout("in-context fetch cleanup".into()))?
}

fn header<'a>(headers: &'a [Value], name: &'a str) -> impl Iterator<Item = &'a str> {
    headers.iter().filter_map(move |h| {
        h["name"]
            .as_str()
            .filter(|n| n.eq_ignore_ascii_case(name))?;
        h["value"].as_str()
    })
}

fn field<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    object[key].as_str().ok_or_else(invalid_response)
}

fn invalid_response() -> Error {
    Error::protocol("invalid in-context fetch event or response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_has_label_boundaries_and_never_allows_downgrade() {
        let hosts = ["*.example.test", "Exact.test", "localhost", "*.local.test"];
        for (text, require_https, allowed) in [
            ("https://example.test", false, false),
            ("https://a.b.EXAMPLE.test:8443", false, true),
            ("https://badexample.test", false, false),
            ("https://example.test.bad", false, false),
            ("https://exact.test", false, true),
            ("https://exact.test.evil", false, false),
            ("https://user:password@exact.test", false, false),
            ("http://sub.local.test", false, false),
            ("http://127.0.0.1", false, false),
            ("http://localhost:8000", false, true),
            ("http://localhost:8000", true, false),
            ("file:///tmp/fixture", false, false),
        ] {
            assert_eq!(
                validate(&Url::parse(text).unwrap(), &hosts, require_https).is_ok(),
                allowed,
                "{text}"
            );
        }
    }
}
