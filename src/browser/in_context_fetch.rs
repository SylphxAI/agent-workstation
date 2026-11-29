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

fn origin_url(text: &str, hosts: &[&str], require_https: bool) -> Result<Url> {
    let origin = Url::parse(text).map_err(|_| refused())?;
    validate(&origin, hosts, require_https)?;
    if origin.path() != "/" || origin.query().is_some() || origin.fragment().is_some() {
        return Err(refused());
    }
    Ok(origin)
}

pub(crate) async fn fetch(
    endpoint: &str,
    url: &str,
    bootstrap_origin: &str,
    hosts: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<InContextFetchResponse> {
    let mut url = Url::parse(url).map_err(|_| refused())?;
    validate(&url, hosts, false)?;
    url.set_fragment(None);
    let bootstrap = origin_url(bootstrap_origin, hosts, url.scheme() == "https")?;
    validate(&url, hosts, bootstrap.scheme() == "https")?;
    tokio::time::timeout(timeout, async {
        // This connection owns the hidden target. Disconnect also cleans up
        // if creation is cancelled before the id is received.
        let cdp = Cdp::connect_bounded(endpoint, Some(256 * 1024)).await?;
        let mut target = Target::new(cdp, timeout).await?;
        let response = target.run(&bootstrap, &url, hosts, max_bytes).await;
        let cleanup = target.close().await;
        response.and_then(|response| cleanup.map(|()| response))
    })
    .await
    .map_err(|_| Error::Timeout("in-context fetch".into()))?
}

struct Target {
    cdp: Cdp,
    id: String,
    session: String,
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
            cdp,
            id: field(&created, "targetId")?.to_owned(),
            session: String::new(),
            timeout,
        };
        let params = json!({"targetId":target.id,"flatten":true});
        let attached = target
            .cdp
            .call_in(None, "Target.attachToTarget", params, timeout)
            .await?;
        target.session = field(&attached, "sessionId")?.to_owned();
        Ok(target)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.cdp
            .call_in(Some(&self.session), method, params, self.timeout)
            .await
            // Backend diagnostics may echo arguments or response data.
            .map_err(|_| Error::protocol(format!("in-context fetch: {method} failed")))
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.cdp
            .send_command(Some(&self.session), method, params)
            .await
            .map_err(|_| Error::protocol(format!("in-context fetch: {method} send failed")))
    }

    async fn close(mut self) -> Result<()> {
        tokio::time::timeout(CLEANUP, async {
            let result = self
                .cdp
                .call_in(
                    None,
                    "Target.closeTarget",
                    json!({"targetId":self.id}),
                    CLEANUP,
                )
                .await
                .map_err(|_| Error::protocol("in-context fetch: Target.closeTarget failed"))?;
            if result["success"] != true {
                return Err(Error::protocol("in-context fetch target was not closed"));
            }
            Ok(())
        })
        .await
        .map_err(|_| Error::Timeout("in-context fetch cleanup".into()))?
    }

    // No real document is loaded: a navigation can otherwise process HTTP 103
    // preloads outside the Fetch interceptor. The caller supplies a compatible
    // web origin; some request hosts (e.g. browser stores) are privileged as
    // documents and must only be contacted as subresources.
    async fn bootstrap(&mut self, origin: &Url) -> Result<()> {
        let navigate = self
            .send("Page.navigate", json!({"url":origin.as_str()}))
            .await?;
        let mut fulfill = None;
        let mut navigated = false;
        let mut fulfilled = false;
        while !navigated || !fulfilled {
            let error = || Error::protocol("in-context fetch bootstrap did not commit");
            let msg = self.cdp.next_message().await.map_err(|_| error())?;
            if msg["sessionId"] != self.session {
                continue;
            }
            if let Some(id) = msg["id"].as_u64() {
                if id == navigate {
                    if fulfill.is_none()
                        || msg.get("error").is_some()
                        || msg["result"].get("errorText").is_some()
                    {
                        return Err(error());
                    }
                    navigated = true;
                } else if Some(id) == fulfill {
                    if msg.get("error").is_some() {
                        return Err(Error::protocol(
                            "in-context fetch: Fetch.fulfillRequest failed",
                        ));
                    }
                    fulfilled = true;
                }
            } else if msg["method"] == "Fetch.requestPaused" {
                let paused = &msg["params"];
                if fulfill.is_some()
                    || paused["resourceType"] != "Document"
                    || paused["request"]["method"] != "GET"
                    || paused["request"]["url"] != origin.as_str()
                    || paused.get("responseStatusCode").is_some()
                    || paused.get("responseErrorReason").is_some()
                {
                    return Err(error());
                }
                // Read both replies here: a synchronous call waiting for the
                // fulfill ACK could discard Page.navigate's concurrent reply.
                fulfill = Some(self.send("Fetch.fulfillRequest", json!({
                    "requestId":field(paused, "requestId")?,"responseCode":200,"responseHeaders":[
                        {"name":"Content-Type","value":"text/html; charset=utf-8"},
                        {"name":"Cache-Control","value":"no-store"},
                        {"name":"Content-Security-Policy","value":"default-src 'none'; connect-src http: https:"}
                    ],"body":""
                })).await?);
            }
        }
        Ok(())
    }

    async fn run(
        &mut self,
        origin: &Url,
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

        self.bootstrap(origin).await?;
        let expression = format!(
            "void fetch({}, {{credentials:'include',mode:'no-cors'}}).catch(() => {{}})",
            json!(initial.as_str())
        );
        let evaluation = self
            .call("Runtime.evaluate", json!({"expression":expression}))
            .await?;
        if evaluation.get("exceptionDetails").is_some() {
            return Err(Error::protocol("in-context fetch could not start"));
        }
        let mut require_https = initial.scheme() == "https" || origin.scheme() == "https";
        loop {
            let msg = self
                .cdp
                .next_message()
                .await
                .map_err(|_| invalid_response())?;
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
            if !matches!(paused["resourceType"].as_str(), Some("Fetch" | "XHR"))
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
        let body = self.read_stream(stream, max_bytes).await;
        let closed = self.call("IO.close", json!({"handle":stream})).await;
        body.and_then(|body| closed.map(|_| body))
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
    fn bootstrap_requires_an_allowed_origin_and_respects_https() {
        let hosts = ["clients2.google.com", "localhost"];
        assert!(origin_url("https://clients2.google.com", &hosts, true).is_ok());
        for input in [
            "https://chrome.google.com/",
            "https://clients2.google.com/path",
            "https://clients2.google.com/?query",
            "https://clients2.google.com/#fragment",
            "http://localhost/",
        ] {
            assert!(matches!(
                origin_url(input, &hosts, true),
                Err(Error::Refused(_))
            ));
        }
    }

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
