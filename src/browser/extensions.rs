//! Browser-scoped management of trusted, unpacked extensions.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::{BrowserConfig, Web};
use crate::cdp::{CALL_TIMEOUT, Cdp};
use crate::{Error, Result};

impl Web {
    /// Load a trusted unpacked extension from an existing directory containing
    /// `manifest.json`, returning the browser-assigned extension ID. The path
    /// must be visible at the same absolute location to the browser process.
    ///
    /// Start the browser with [`BrowserConfig::enable_extension_debugging`].
    /// Only install code you trust: extensions can act in the browser profile.
    pub async fn load_unpacked_extension(
        &self,
        path: &Path,
        enable_in_incognito: bool,
    ) -> Result<String> {
        let path = extension_dir(path)?;
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        load(&mut cdp, &path, enable_in_incognito, CALL_TIMEOUT).await
    }

    /// Uninstall an unpacked extension by its 32-character lowercase `a..p` ID.
    /// If the browser reports that the extension could not be found, this is
    /// a successful no-op; other failures (including unsupported CDP) are returned.
    pub async fn uninstall_extension(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(Error::InvalidInput(
                "extension ID must be 32 lowercase letters in a..p".into(),
            ));
        }
        let mut cdp = Cdp::connect(self.cdp.endpoint()).await?;
        uninstall(&mut cdp, id, CALL_TIMEOUT).await
    }
}

pub(super) fn extension_dir(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize().map_err(|err| {
        if err.kind() == ErrorKind::NotFound {
            Error::NotFound(format!("extension directory: {}", path.display()))
        } else {
            err.into()
        }
    })?;
    if !canonical.metadata()?.is_dir() {
        return Err(Error::InvalidInput(format!(
            "extension path is not a directory: {}",
            canonical.display()
        )));
    }
    let manifest = canonical.join("manifest.json");
    match manifest.metadata() {
        Ok(meta) if meta.is_file() => Ok(canonical),
        Ok(_) => Err(Error::InvalidInput(format!(
            "extension manifest.json is not a file: {}",
            manifest.display()
        ))),
        Err(err) if err.kind() == ErrorKind::NotFound => Err(Error::NotFound(format!(
            "extension manifest: {}",
            manifest.display()
        ))),
        Err(err) => Err(err.into()),
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| (b'a'..=b'p').contains(&c))
}

pub(super) async fn load(
    cdp: &mut Cdp,
    canonical_path: &Path,
    enable_in_incognito: bool,
    timeout: Duration,
) -> Result<String> {
    let path = canonical_path
        .to_str()
        .ok_or_else(|| Error::InvalidInput("extension path is not valid UTF-8".into()))?;
    let value = call(
        cdp,
        "Extensions.loadUnpacked",
        json!({"path": path, "enableInIncognito": enable_in_incognito}),
        timeout,
    )
    .await?;
    value["id"]
        .as_str()
        .filter(|id| valid_id(id))
        .map(str::to_owned)
        .ok_or_else(|| Error::protocol("Extensions.loadUnpacked returned no valid extension ID"))
}

pub(super) async fn uninstall(cdp: &mut Cdp, id: &str, timeout: Duration) -> Result<()> {
    match call(cdp, "Extensions.uninstall", json!({"id": id}), timeout).await {
        Ok(_) => Ok(()),
        Err(Error::Protocol(msg))
            if msg
                .to_ascii_lowercase()
                .contains("could not find extension") =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

async fn call(cdp: &mut Cdp, method: &str, params: Value, timeout: Duration) -> Result<Value> {
    match cdp.call_in(None, method, params, timeout).await {
        Err(Error::Protocol(msg))
            if msg.contains("Method not available") || msg.contains("wasn't found") =>
        {
            Err(Error::Unsupported(format!(
                "{method} is unavailable; use a Chromium build that supports it and launch with {}",
                BrowserConfig::EXTENSION_DEBUGGING_FLAG
            )))
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    const ID: &str = "abcdefghijklmnopabcdefghijklmnop";

    async fn mock(
        exchanges: Vec<(&'static str, Value, Value)>,
    ) -> (Web, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut main = tokio_tungstenite::accept_async(stream).await.unwrap();
            let request: Value =
                serde_json::from_str(main.next().await.unwrap().unwrap().to_text().unwrap())
                    .unwrap();
            assert_eq!(request["method"], "Target.attachToTarget");
            main.send(Message::Text(
                json!({"id": request["id"], "result": {"sessionId": "page-session"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            for (method, params, mut reply) in exchanges {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let request: Value =
                    serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(request["method"], method);
                assert_eq!(request["params"], params);
                assert!(request.get("sessionId").is_none());
                reply["id"] = request["id"].clone();
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });
        let mut cdp = Cdp::connect(&endpoint).await.unwrap();
        cdp.attach("page").await.unwrap();
        (
            Web {
                cdp,
                active: Some("page".into()),
                refs: None,
                dropped: None,
                nonce: String::new(),
                snapshots: 0,
                capture: Default::default(),
                cdp_reconnects: 0,
                recovery_attempted: false,
                held: vec![],
                webauthn_proxy_active: Default::default(),
                webmcp_registry: String::new(),
                webmcp_discovery: None,
                webmcp_worker: None,
            },
            server,
        )
    }

    #[tokio::test]
    async fn validates_before_cdp_and_round_trips_browser_commands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".");
        let canonical = path.canonicalize().unwrap();
        let (web, server) = mock(vec![
            (
                "Extensions.loadUnpacked",
                json!({"path": canonical, "enableInIncognito": true}),
                json!({"result": {"id": ID}}),
            ),
            (
                "Extensions.uninstall",
                json!({"id": ID}),
                json!({"result": {}}),
            ),
            (
                "Extensions.uninstall",
                json!({"id": ID}),
                json!({"error": {"message": "Could not find extension"}}),
            ),
            (
                "Extensions.uninstall",
                json!({"id": ID}),
                json!({"error": {"message": "Cannot uninstall this extension"}}),
            ),
        ])
        .await;
        assert!(
            matches!(web.load_unpacked_extension(&path, true).await, Err(Error::NotFound(msg)) if msg.contains("manifest.json"))
        );
        for id in [
            "",
            "abcdefghijklmnop",
            "Abcdefghijklmnopabcdefghijklmnop",
            "qrstuvwxqrstuvwxqrstuvwxqrstuvwx",
        ] {
            assert!(matches!(
                web.uninstall_extension(id).await,
                Err(Error::InvalidInput(_))
            ));
        }
        std::fs::write(path.join("manifest.json"), "{}").unwrap();
        assert_eq!(web.load_unpacked_extension(&path, true).await.unwrap(), ID);
        web.uninstall_extension(ID).await.unwrap();
        web.uninstall_extension(ID).await.unwrap();
        assert!(matches!(
            web.uninstall_extension(ID).await,
            Err(Error::Protocol(_))
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn maps_unavailable_methods_and_rejects_missing_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("manifest.json"), "{}").unwrap();
        let params =
            json!({"path": dir.path().canonicalize().unwrap(), "enableInIncognito": false});
        let (web, server) = mock(vec![
            (
                "Extensions.loadUnpacked",
                params.clone(),
                json!({"error": {"message": "Method not available."}}),
            ),
            (
                "Extensions.loadUnpacked",
                params.clone(),
                json!({"error": {"message": "'Extensions.loadUnpacked' wasn't found"}}),
            ),
            ("Extensions.loadUnpacked", params, json!({"result": {}})),
        ])
        .await;
        for _ in 0..2 {
            assert!(
                matches!(web.load_unpacked_extension(dir.path(), false).await, Err(Error::Unsupported(msg)) if msg.contains(BrowserConfig::EXTENSION_DEBUGGING_FLAG))
            );
        }
        assert!(matches!(
            web.load_unpacked_extension(dir.path(), false).await,
            Err(Error::Protocol(_))
        ));
        server.await.unwrap();
    }
}
