//! Live readback against a Chrome Web Store URL using a disposable, signed-out profile.
#![cfg(target_os = "linux")]

use std::time::Duration;

use agent_workstation::browser::{Browser, Web};
use agent_workstation::{BrowserConfig, Fingerprint};
use serde_json::json;

#[tokio::test]
async fn live_web_store_unauthorized_keeps_browser_usable() {
    let (Ok(binary), Ok(url)) = (
        std::env::var("AGENT_WORKSTATION_FETCH_BROWSER"),
        std::env::var("AGENT_WORKSTATION_FETCH_CWS_URL"),
    ) else {
        eprintln!(
            "set AGENT_WORKSTATION_FETCH_BROWSER and AGENT_WORKSTATION_FETCH_CWS_URL for live CWS"
        );
        return;
    };
    let profile = tempfile::tempdir().unwrap();
    let log = profile.path().join("chrome.log");
    let mut config = BrowserConfig::new(binary);
    config.extra_args.push("--headless=new".into());
    config.enable_extension_debugging();
    if std::env::var_os("AGENT_WORKSTATION_FETCH_NO_SANDBOX").is_some() {
        config.extra_args.push("--no-sandbox".into());
    }
    let browser = Browser::launch(
        &config,
        &[],
        profile.path(),
        &Fingerprint::generate("cws", &Default::default()),
        None,
        &log,
    )
    .await
    .unwrap();
    let mut web = Web::connect(browser.endpoint()).await.unwrap();
    let response = web
        .fetch_in_context(
            &url,
            "https://clients2.google.com",
            &[
                "clients2.google.com",
                "chrome.google.com",
                "clients2.googleusercontent.com",
            ],
            1024 * 1024,
            Duration::from_secs(15),
        )
        .await
        .unwrap();
    assert_eq!(response.status, 401);
    let start = std::time::Instant::now();
    tokio::time::timeout(Duration::from_millis(200), async {
        assert_eq!(web.tabs().await.unwrap().len(), 1);
        assert_eq!(web.eval("21 * 2").await.unwrap(), json!(42));
    })
    .await
    .expect("the live browser must still respond after CWS returns 401");
    eprintln!(
        "CWS returned 401; live tabs + script completed in {:?}",
        start.elapsed()
    );
}
