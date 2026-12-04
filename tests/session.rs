//! Session behaviour on a real headless-Wayland desktop: in-page keys and
//! focus, ref lifetimes, CSS selectors, scripts, cookies, page images, the
//! desktop clipboard and pointer, held keys, mouse history buttons, leases
//! and closing.
//!
//! Runs only with `AGENT_WORKSTATION_HEADFUL=1`; see `tests/desktop.rs` for
//! the environment.

#![cfg(target_os = "linux")]

use std::time::Duration;

use agent_workstation::cdp::Cdp;
use agent_workstation::{
    Agent, BrowserConfig, Button, Cookie, DesktopSession, Error, Input, Profile, SessionConfig,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn headful() -> bool {
    let on = std::env::var("AGENT_WORKSTATION_HEADFUL").as_deref() == Ok("1");
    if !on {
        eprintln!("skipped: set AGENT_WORKSTATION_HEADFUL=1");
    }
    on
}

const FORM: &str = r#"<!doctype html><title>Form</title>
<form action="/submitted" method="get"><input id="q" name="q" aria-label="Query"></form>
<a href="/next">Next</a>
<button id="mod" style="display:block;width:100%;height:120px" onclick="out.textContent='shift='+event.shiftKey+' ctrl='+event.ctrlKey">Mod</button>
<p id="out">idle</p>
<script>
window.keys = [];
addEventListener('keydown', e => keys.push(['down', e.key, e.repeat, performance.now()]));
addEventListener('keyup', e => keys.push(['up', e.key, false, performance.now()]));
</script>
<div style="height:3000px"></div><p>bottom</p>"#;

/// Serves `FORM` at every path (so navigations stay on the fixture), and
/// sets an HttpOnly cookie.
async fn serve() -> String {
    serve_html(FORM).await
}

async fn serve_html(html: impl Into<std::sync::Arc<str>>) -> String {
    let html = html.into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let html = html.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\nset-cookie: sid=abc; HttpOnly; Path=/\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{html}",
                    html.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/")
}

fn config(profile: &std::path::Path, runtime: &std::path::Path) -> SessionConfig {
    let mut browser = BrowserConfig::new(
        std::env::var("AGENT_WORKSTATION_BROWSER").unwrap_or_else(|_| "/usr/bin/chromium".into()),
    );
    if let Ok(extra) = std::env::var("AGENT_WORKSTATION_BROWSER_ARGS") {
        browser.extra_args = extra.split_whitespace().map(String::from).collect();
    }
    let mut cfg = SessionConfig::new(Profile::new("fixture", profile), browser, runtime);
    cfg.fingerprint_defaults.screen_width = 1280;
    cfg.fingerprint_defaults.screen_height = 800;
    cfg.takeover = None;
    cfg
}

#[tokio::test]
async fn browser_snapshot_reports_control_states_but_not_field_values() {
    if !headful() {
        return;
    }
    let url = serve_html(r#"<!doctype html><title>Controls</title>
        <input id="check" type="checkbox" aria-label="Updates" checked>
        <input id="mixed" type="checkbox" aria-label="Partial">
        <input type="radio" aria-label="Daily" checked>
        <select size="2" aria-label="Regions"><option selected>North</option><option>South</option></select>
        <button disabled>Submit</button>
        <button aria-expanded="true">More</button>
        <button aria-pressed="true">Pin</button>
        <input aria-label="Query" value="fixture-private-query">
        <input type="password" aria-label="Password" value="fixture-private-password">
        <script>document.getElementById('mixed').indeterminate = true;</script>"#).await;
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sess = DesktopSession::start(config(profile.path(), runtime.path()))
        .await
        .unwrap();
    let a = sess.lease("test").unwrap();
    a.navigate(&url).await.unwrap();

    let snap = a.snapshot().await.unwrap();
    for line in [
        r#"checkbox "Updates" [checked] [@e"#,
        r#"checkbox "Partial" [checked=mixed] [@e"#,
        r#"radio "Daily" [checked] [@e"#,
        r#"option "North" [selected] [@e"#,
        r#"button "Submit" [disabled] [@e"#,
        r#"button "More" [expanded] [@e"#,
        r#"button "Pin" [pressed] [@e"#,
        r#"textbox "Query" [@e"#,
        r#"textbox "Password" [@e"#,
    ] {
        assert!(snap.text.contains(line), "missing {line}: {}", snap.text);
    }
    assert!(!snap.text.contains("fixture-private-"));
    assert!(!snap.text.contains('•'));
    a.click(&ref_of(&snap, "Updates")).await.unwrap();
    let snap = a.snapshot().await.unwrap();
    assert!(
        snap.text.contains(r#"checkbox "Updates" [@e"#),
        "{}",
        snap.text
    );
    sess.close().await;
}

/// A second DevTools client on the active tab, for observation only.
async fn observer(a: &Agent<'_>, profile: &std::path::Path) -> Cdp {
    let mut cdp = browser_observer(profile).await;
    let active = a
        .tabs()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.active)
        .unwrap();
    cdp.attach(&active.id).await.unwrap();
    cdp
}

async fn browser_observer(profile: &std::path::Path) -> Cdp {
    let port = std::fs::read_to_string(profile.join("user-data/DevToolsActivePort")).unwrap();
    let mut lines = port.lines();
    let endpoint = format!(
        "ws://127.0.0.1:{}{}",
        lines.next().unwrap(),
        lines.next().unwrap()
    );
    Cdp::connect(&endpoint).await.unwrap()
}

async fn eval(cdp: &mut Cdp, expression: &str) -> Value {
    cdp.call(
        "Runtime.evaluate",
        json!({ "expression": expression, "returnByValue": true }),
    )
    .await
    .unwrap()["result"]["value"]
        .clone()
}

#[tokio::test]
async fn launch_applies_explicit_region_to_an_existing_profile() {
    if !headful() {
        return;
    }
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = config(profile.path(), runtime.path());
    let before = cfg.profile.fingerprint(&Default::default()).unwrap();
    cfg.regional = agent_workstation::RegionalOverrides {
        timezone: Some("Europe/London".into()),
        languages: Some(vec!["en-GB".into(), "en".into()]),
    };
    cfg.browser
        .extra_env
        .push(("LC_ALL".into(), "C.UTF-8".into()));
    // Capture only locale keys in the launch environment, before exec. Some
    // sandboxed runners do not expose a child's environment via procfs.
    let launch_env = runtime.path().join("launch-env");
    cfg.browser.wrapper = vec![
        "/bin/sh".into(),
        "-c".into(),
        r#"receipt="$1"; shift; printf '%s
' "$TZ" "$LANG" "$LANGUAGE" "${LC_ALL-unset}" "$@" > "$receipt"; exec "$@""#
            .into(),
        "capture-regional-env".into(),
        launch_env.to_str().unwrap().into(),
    ];
    let path = cfg.profile.fingerprint_path();
    let desk = DesktopSession::start(cfg).await.unwrap();
    let a = desk.lease("locale").unwrap();
    a.navigate(&serve().await).await.unwrap();
    assert_eq!(
        a.eval("Intl.DateTimeFormat().resolvedOptions().timeZone")
            .await
            .unwrap(),
        "Europe/London"
    );
    assert_eq!(
        a.eval("Array.from(navigator.languages)").await.unwrap(),
        json!(["en-GB", "en"])
    );
    let receipt = std::fs::read_to_string(launch_env).unwrap();
    let receipt: Vec<_> = receipt.lines().collect();
    assert_eq!(
        &receipt[..4],
        ["Europe/London", "en_GB.UTF-8", "en_GB:en", "unset"]
    );
    for flag in ["--lang=en-GB", "--accept-lang=en-GB,en"] {
        assert!(receipt[4..].contains(&flag), "missing {flag}");
    }
    let saved = agent_workstation::Fingerprint::read(&path)
        .unwrap()
        .unwrap();
    assert_eq!(saved, *desk.fingerprint());
    assert_eq!(saved.seed, before.seed);
    assert_eq!(desk.size(), (before.screen_width, before.screen_height));
    desk.close().await;
}

#[tokio::test]
async fn clean_tab_grants_exclusive_human_control_then_resumes_agent() {
    use agent_workstation::{Holder, TakeoverTarget};
    use tower::ServiceExt as _;
    if !headful() {
        return;
    }
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = config(profile.path(), runtime.path());
    cfg.takeover = Some(Default::default());
    let desk = DesktopSession::start(cfg).await.unwrap();
    let a = desk.lease("operator").unwrap();
    let url = serve().await;
    a.navigate(&url).await.unwrap();
    a.fill("#q", "original tab only").await.unwrap();
    let id = a.tabs().await.unwrap()[0].id.clone();
    let mut monitor = browser_observer(profile.path()).await;
    async fn attached(cdp: &mut Cdp, id: &str) -> bool {
        cdp.call("Target.getTargetInfo", json!({"targetId": id}))
            .await
            .unwrap()["targetInfo"]["attached"]
            .as_bool()
            .unwrap()
    }
    assert!(attached(&mut monitor, &id).await);
    let router = desk.takeover_router().unwrap();
    let auth_url = desk.takeover_url().unwrap();
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/take?{}", auth_url.query().unwrap()))
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(router.oneshot(request).await.unwrap().status(), 200);
    assert!(desk.gate().human_may_input());
    assert!(!attached(&mut monitor, &id).await);
    assert_eq!(
        a.eval("document.title").await.unwrap_err().code(),
        "human-in-control"
    );
    assert!(desk.gate().release(None));
    assert_eq!(a.current_url().await.unwrap(), url);
    assert!(attached(&mut monitor, &id).await);
    assert!(
        desk.take_human_control(
            None,
            TakeoverTarget::CleanTab {
                url: "file:///etc/hosts".into()
            }
        )
        .await
        .is_err()
    );
    assert_eq!(desk.gate().holder(), Holder::Agent);

    let clean = format!("{url}clean");
    assert!(matches!(
        desk.take_human_control(None, TakeoverTarget::CleanTab { url: clean.clone() })
            .await
            .unwrap(),
        Holder::Human { .. }
    ));
    let tabs = monitor.pages().await.unwrap();
    assert_eq!(tabs.len(), 2);
    let clean_id = tabs.iter().find(|t| t["targetId"] != id).unwrap()["targetId"]
        .as_str()
        .unwrap();
    assert!(!attached(&mut monitor, &id).await);
    assert!(!attached(&mut monitor, clean_id).await);
    assert!(
        desk.take_human_control(None, TakeoverTarget::CleanTab { url: clean.clone() })
            .await
            .is_err()
    );
    assert_eq!(monitor.pages().await.unwrap().len(), 2);
    assert!(desk.gate().release(Some("done".into())));
    expect_url(&a, &clean).await;
    assert!(attached(&mut monitor, clean_id).await);
    assert_eq!(
        a.eval("document.getElementById('q').value").await.unwrap(),
        ""
    );
    assert_eq!(a.eval("window.keys.length").await.unwrap(), 0);
    a.select_tab(&id).await.unwrap();
    assert_eq!(
        a.eval("document.getElementById('q').value").await.unwrap(),
        "original tab only"
    );
    desk.close().await;
}

/// Observe a navigation's outcome; never repeat input.
async fn expect_url(a: &Agent<'_>, expected: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let actual = a.current_url().await.unwrap();
        if actual == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {expected}, got {actual}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn ref_of(snapshot: &agent_workstation::Snapshot, name: &str) -> String {
    let line = snapshot
        .text
        .lines()
        .find(|l| l.contains(name))
        .unwrap_or_else(|| panic!("{name} in {}", snapshot.text));
    format!(
        "@{}",
        line.rsplit("[@").next().unwrap().trim_end_matches(']')
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn page_keys_focus_refs_and_selectors() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();

    // B6: after a DevTools navigation the page, not the address bar, has
    // keyboard focus, so a desktop Return submits the focused form.
    a.navigate(&url).await.unwrap();
    let mut obs = observer(&a, profile.path()).await;
    assert_eq!(eval(&mut obs, "document.hasFocus()").await, true);
    a.fill("#q", "desktop").await.unwrap();
    a.key("Return").await.unwrap();
    expect_url(&a, &format!("{url}submitted?q=desktop")).await;

    // An in-page Enter reaches the field whatever native focus is on.
    a.navigate(&url).await.unwrap();
    a.key("ctrl+l").await.unwrap();
    let snap = a.snapshot().await.unwrap();
    let query = ref_of(&snap, "textbox \"Query\"");
    a.fill(&query, "page").await.unwrap();
    a.press("Enter").await.unwrap();
    expect_url(&a, &format!("{url}submitted?q=page")).await;
    let mut obs = observer(&a, profile.path()).await;
    // In-page shortcuts never reach the browser: focus stays in the page.
    a.press("ctrl+l").await.unwrap();
    assert_eq!(eval(&mut obs, "document.hasFocus()").await, true);

    // B7: a navigation the page makes invalidates the refs it had.
    let snap = a.snapshot().await.unwrap();
    let next = ref_of(&snap, "link \"Next\"");
    let qualified = format!("@{}:{}", snap.id, next.trim_start_matches('@'));
    a.click(&qualified).await.unwrap();
    expect_url(&a, &format!("{url}next")).await;
    for stale in [next.as_str(), qualified.as_str()] {
        let err = a.click(stale).await.unwrap_err();
        assert!(matches!(err, Error::StaleRef(_)), "{stale}: {err}");
    }
    let snap = a.snapshot().await.unwrap();
    let mut obs = observer(&a, profile.path()).await;
    eval(&mut obs, "location.href = '/scripted'").await;
    expect_url(&a, &format!("{url}scripted")).await;
    let err = a.fill(&ref_of(&snap, "Query"), "x").await.unwrap_err();
    assert!(matches!(err, Error::StaleRef(_)), "{err}");
    // A newer snapshot replaces the older one's refs.
    let old = a.snapshot().await.unwrap();
    let new = a.snapshot().await.unwrap();
    assert_ne!(old.id, new.id);
    let err = a.click(&format!("@{}:e1", old.id)).await.unwrap_err();
    assert!(matches!(err, Error::StaleRef(_)), "{err}");
    a.click(&format!("@{}:e1", new.id)).await.unwrap();
    assert!(matches!(
        a.click("@e999").await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        a.click("#absent").await.unwrap_err(),
        Error::NotFound(_)
    ));
    assert!(matches!(
        a.click("@not a ref").await.unwrap_err(),
        Error::InvalidInput(_)
    ));

    // B8: closing the last tab leaves a blank one, and the browser runs on.
    let only = a.tabs().await.unwrap();
    assert_eq!(only.len(), 1);
    a.close_tab(&only[0].id).await.unwrap();
    let tabs = a.tabs().await.unwrap();
    assert_eq!(tabs.len(), 1);
    assert!(tabs[0].active && tabs[0].id != only[0].id);
    a.navigate(&url).await.unwrap();
    assert!(matches!(
        a.close_tab("no-such-tab").await.unwrap_err(),
        Error::NotFound(_)
    ));
    desk.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn page_held_keys_scripts_html_cookies_and_images() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    a.navigate(&url).await.unwrap();

    // Held page modifiers apply to clicks until released.
    a.key_down("shift").await.unwrap();
    assert_eq!(a.held_keys().await.unwrap(), ["Shift"]);
    a.click("#mod").await.unwrap();
    assert_eq!(
        a.eval("out.textContent").await.unwrap(),
        "shift=true ctrl=false"
    );
    a.release_keys().await.unwrap();
    assert!(a.held_keys().await.unwrap().is_empty());
    a.click("#mod").await.unwrap();
    assert_eq!(
        a.eval("out.textContent").await.unwrap(),
        "shift=false ctrl=false"
    );
    a.eval("keys.length = 0").await.unwrap();
    a.press_and_hold("w", Duration::from_millis(300))
        .await
        .unwrap();
    let keys = a.eval("keys").await.unwrap();
    let keys = keys.as_array().unwrap();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert_eq!((&keys[0][0], &keys[0][1]), (&json!("down"), &json!("w")));
    assert_eq!((&keys[1][0], &keys[1][1]), (&json!("up"), &json!("w")));
    let held_ms = keys[1][3].as_f64().unwrap() - keys[0][3].as_f64().unwrap();
    assert!(held_ms >= 250.0, "held {held_ms} ms");
    assert!(
        a.press_and_hold("w", Duration::from_secs(11))
            .await
            .is_err()
    );

    // Scripts, HTML.
    assert_eq!(a.eval("1 + 2").await.unwrap(), 3);
    assert_eq!(
        a.eval("Promise.resolve({ a: 1 })").await.unwrap(),
        json!({ "a": 1 })
    );
    assert_eq!(a.eval("undefined").await.unwrap(), Value::Null);
    let err = a.eval("throw new Error('boom')").await.unwrap_err();
    assert!(
        matches!(&err, Error::Script(m) if m.contains("boom")),
        "{err}"
    );
    assert!(
        a.html(Some("#mod"))
            .await
            .unwrap()
            .starts_with("<button id=\"mod\"")
    );
    let snap = a.snapshot().await.unwrap();
    assert!(
        a.html(Some(&ref_of(&snap, "button \"Mod\"")))
            .await
            .unwrap()
            .contains(">Mod</button>")
    );
    assert!(
        a.html(None)
            .await
            .unwrap()
            .starts_with("<!DOCTYPE html><html>")
    );

    // Cookies: HttpOnly cookies are visible to the caller, not the page.
    let cookies = a.cookies(&[]).await.unwrap();
    let sid = cookies.iter().find(|c| c.name == "sid").expect("sid");
    assert_eq!((sid.value.as_str(), sid.http_only), ("abc", Some(true)));
    a.set_cookies(&[Cookie {
        name: "x".into(),
        value: "1".into(),
        url: Some(url.clone()),
        ..Default::default()
    }])
    .await
    .unwrap();
    assert!(
        a.eval("document.cookie")
            .await
            .unwrap()
            .as_str()
            .unwrap()
            .contains("x=1")
    );
    assert!(
        a.set_cookies(&[Cookie {
            name: "y".into(),
            value: "1".into(),
            ..Default::default()
        }])
        .await
        .is_err(),
        "a cookie needs a url or domain"
    );
    a.delete_cookies("x", None).await.unwrap();
    assert!(!a.cookies(&[]).await.unwrap().iter().any(|c| c.name == "x"));
    a.clear_cookies().await.unwrap();
    assert!(a.cookies(&[]).await.unwrap().is_empty());

    // Page images: the viewport, and the whole scrollable page.
    let view = a.page_screenshot(false).await.unwrap();
    let full = a.page_screenshot(true).await.unwrap();
    assert_eq!(&view.png[1..4], b"PNG");
    assert_eq!(&full.png[1..4], b"PNG");
    assert!(view.height < 800 && full.height > 3000, "{view:?} {full:?}");
    assert!(!full.truncated);
    desk.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_clipboard_pointer_held_keys_and_history_buttons() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    assert_eq!(a.pointer_position().unwrap(), Some((640.0, 400.0)));
    a.navigate(&url).await.unwrap();

    // Clipboard, both ways, through the real browser.
    let text = "clip ✓ 42";
    a.set_clipboard_text(text).await.unwrap();
    assert_eq!(a.clipboard_text().await.unwrap().as_deref(), Some(text));
    a.focus("#q").await.unwrap();
    a.key("ctrl+v").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while a.eval("q.value").await.unwrap() != text {
        assert!(tokio::time::Instant::now() < deadline, "paste never landed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    a.eval("q.value = 'copied from the page'").await.unwrap();
    a.focus("#q").await.unwrap();
    a.key("ctrl+a").await.unwrap();
    a.key("ctrl+c").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while a.clipboard_text().await.unwrap().as_deref() != Some("copied from the page") {
        assert!(tokio::time::Instant::now() < deadline, "copy never landed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // A modifier held across pointer input reaches the page's click. The
    // button is tall: the chrome height estimate below is within its margin.
    let center = a
        .eval(
            "(() => { const r = mod.getBoundingClientRect(); \
             return [r.left + r.width / 2, r.top + r.height / 2 + (outerHeight - innerHeight)]; })()",
        )
        .await
        .unwrap();
    let (x, y) = (center[0].as_f64().unwrap(), center[1].as_f64().unwrap());
    a.input(vec![
        Input::KeyDown("ctrl".into()),
        Input::Move { x, y },
        Input::Button {
            button: Button::Left,
            pressed: true,
        },
        Input::Button {
            button: Button::Left,
            pressed: false,
        },
        Input::KeyUp("ctrl".into()),
    ])
    .await
    .unwrap();
    assert_eq!(
        a.eval("out.textContent").await.unwrap(),
        "shift=false ctrl=true"
    );
    assert_eq!(a.pointer_position().unwrap(), Some((x, y)));
    // Keys still held when the steps end are released.
    a.input(vec![Input::KeyDown("shift".into())]).await.unwrap();
    a.click_at(x, y, Button::Left).await.unwrap();
    assert_eq!(
        a.eval("out.textContent").await.unwrap(),
        "shift=false ctrl=false"
    );

    // A held desktop key is one press and one release, the hold apart.
    a.focus("#q").await.unwrap();
    a.eval("keys.length = 0").await.unwrap();
    a.hold_key("a", Duration::from_millis(300)).await.unwrap();
    let keys = a.eval("keys.filter(k => !k[2])").await.unwrap();
    let keys = keys.as_array().unwrap();
    assert_eq!(keys.len(), 2, "{keys:?}");
    let held_ms = keys[1][3].as_f64().unwrap() - keys[0][3].as_f64().unwrap();
    assert!(held_ms >= 250.0, "held {held_ms} ms");

    // History mouse buttons.
    a.navigate(&format!("{url}two")).await.unwrap();
    a.click_at(640.0, 600.0, Button::Back).await.unwrap();
    expect_url(&a, &url).await;
    a.click_at(640.0, 600.0, Button::Forward).await.unwrap();
    expect_url(&a, &format!("{url}two")).await;
    desk.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conditional_close_preserves_takeover_and_drains_admitted_work() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("a").unwrap();
    a.navigate(&url).await.unwrap();
    a.fill("#q", "unsaved").await.unwrap();
    let mut monitor = observer(&a, profile.path()).await;

    // A caller's Agent snapshot is no longer authoritative after take().
    assert_eq!(desk.gate().holder(), agent_workstation::Holder::Agent);
    let human = desk.gate().take(Some("viewer".into())).await.unwrap();
    assert!(!desk.close_if_agent().await);
    assert!(!desk.is_closed());
    assert_eq!(desk.gate().holder(), human);
    assert_eq!(desk.leaseholder().unwrap().principal, "a");
    assert_eq!(a.read().await.unwrap_err().code(), "human-in-control");
    assert_eq!(
        eval(&mut monitor, "document.querySelector('#q').value").await,
        "unsaved"
    );
    assert!(desk.gate().release(None));
    assert_eq!(a.current_url().await.unwrap(), url);

    // The observer confirms that eval holds the work mutex before close
    // begins. Resolve it only after closure has refused new admissions.
    let (held, ()) = tokio::join!(
        a.eval("window.inFlight = true; new Promise(resolve => { window.finish = () => resolve('finished'); })"),
        async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while eval(&mut monitor, "window.inFlight === true").await != true {
                    tokio::task::yield_now().await;
                }
            }).await.unwrap();
            let closing = desk.close_if_agent();
            tokio::pin!(closing);
            tokio::select! {
                result = &mut closing => panic!("closed before admitted work finished: {result}"),
                () = async {
                    while !desk.is_closed() {
                        tokio::task::yield_now().await;
                    }
                } => {}
            }
            assert_eq!(a.read().await.unwrap_err().code(), "closed");
            eval(&mut monitor, "window.finish(); true").await;
            assert!(closing.await);
        }
    );
    assert_eq!(held.unwrap(), "finished");
    assert!(!desk.close_if_agent().await);
    assert_eq!(desk.lease("a").unwrap_err().code(), "closed");
    desk.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_agent_holds_a_desktop_and_close_waits_for_calls() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    a.navigate(&url).await.unwrap();
    let err = desk.lease("agent-b").unwrap_err();
    assert!(
        matches!(&err, Error::Leased { principal, .. } if principal == "agent-a"),
        "{err}"
    );
    assert_eq!(desk.leaseholder().unwrap().principal, "agent-a");
    // A person's control pauses the holder.
    desk.gate().take(None).await.unwrap();
    assert!(matches!(
        a.read().await.unwrap_err(),
        Error::HumanInControl { .. }
    ));
    desk.gate().release(Some("done".into()));
    assert!(a.read().await.is_ok());

    // Handing the desktop over: the old view is refused from then on.
    let stale_view = a.clone();
    assert!(a.release());
    let b = desk.lease("agent-b").unwrap();
    assert!(matches!(
        stale_view.read().await.unwrap_err(),
        Error::Leased { .. }
    ));
    assert_eq!(b.current_url().await.unwrap(), url);

    // Close waits for a call in flight, then refuses new ones.
    let started = tokio::time::Instant::now();
    let (held, ()) = tokio::join!(
        b.press_and_hold("shift", Duration::from_millis(500)),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            desk.close().await;
        }
    );
    held.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert!(matches!(b.read().await.unwrap_err(), Error::Closed));
    assert!(matches!(desk.lease("agent-c").unwrap_err(), Error::Closed));
    desk.close().await;
}

/// A login page whose form leads to a page without one, so the browser
/// offers to save the password; the login sets a session cookie.
async fn serve_login() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let (extra, body) = if buf[..n].starts_with(b"POST") {
                    (
                        "set-cookie: session=signed-in; Max-Age=86400; Path=/\r\n",
                        "<!doctype html><title>Welcome</title><h1>Signed in</h1>",
                    )
                } else {
                    (
                        "",
                        "<!doctype html><title>Login</title><form method=post action=/login>\
                         <input name=email aria-label=Email><input name=password type=password \
                         aria-label=Password><button>Go</button></form>\
                         <p id=c></p><script>c.textContent = document.cookie</script>",
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_with_an_extension_flushes_the_profile_before_desktop_teardown() {
    if !headful() {
        return;
    }
    let (profile, rt, extension) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    std::fs::write(
        extension.path().join("manifest.json"),
        r#"{"manifest_version":3,"name":"Shutdown fixture","version":"1.0",
            "background":{"service_worker":"worker.js"}}"#,
    )
    .unwrap();
    std::fs::write(
        extension.path().join("worker.js"),
        "self.fixtureReady = true;",
    )
    .unwrap();

    let run = rt.path().join("a");
    let mut cfg = config(profile.path(), &run);
    cfg.browser.extra_args.extend([
        format!("--load-extension={}", extension.path().display()),
        // An idle MV3 worker need not hold the browser open on every build.
        // Force the no-window keepalive independently of that implementation detail.
        "--keep-alive-for-test".into(),
        "--enable-logging=stderr".into(),
        "--vmodule=shutdown_signal_handlers_posix=1".into(),
    ]);
    cfg.browser.enable_webauthn_proxy(); // Branded Chrome ignores --load-extension.
    let desk = DesktopSession::start(cfg).await.unwrap();
    let agent = desk.lease("fixture").unwrap();
    let url = serve_login().await;
    agent.navigate(&url).await.unwrap();
    let mut cdp = browser_observer(profile.path()).await;
    let worker = tokio::time::timeout(Duration::from_secs(10), async {
        let mut installed = false;
        loop {
            let targets = cdp.call("Target.getTargets", json!({})).await.unwrap();
            if let Some(worker) = targets["targetInfos"].as_array().unwrap().iter().find(|t| {
                t["type"] == "service_worker"
                    && t["url"].as_str().is_some_and(|url| {
                        url.starts_with("chrome-extension://") && url.ends_with("/worker.js")
                    })
            }) {
                break worker["targetId"].as_str().unwrap().to_owned();
            }
            if !installed {
                let extensions = cdp
                    .call("Extensions.getExtensions", json!({}))
                    .await
                    .unwrap();
                if extensions["extensions"].as_array().unwrap().is_empty() {
                    cdp.call("Extensions.loadUnpacked", json!({"path": extension.path()}))
                        .await
                        .unwrap();
                }
                installed = true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("MV3 worker target did not start");
    let mut worker_cdp = browser_observer(profile.path()).await;
    worker_cdp.attach(&worker).await.unwrap(); // Attached workers do not idle out.
    tokio::time::timeout(Duration::from_secs(5), async {
        while eval(&mut worker_cdp, "self.fixtureReady === true").await != true {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("MV3 worker script did not run");

    let pages = cdp.pages().await.unwrap();
    assert_eq!(pages.len(), 1);
    let target = pages[0]["targetId"].as_str().unwrap();
    cdp.call("Target.setDiscoverTargets", json!({"discover": true}))
        .await
        .unwrap();
    agent
        .eval("document.cookie = 'flush=worker-active; Max-Age=86400; Path=/'")
        .await
        .unwrap();
    let closing = desk.close();
    tokio::pin!(closing);
    tokio::select! {
        () = &mut closing => panic!("browser did not survive its last tab closing"),
        result = cdp.wait_target_destroyed(target, Duration::from_secs(10)) => result.unwrap(),
    }
    for socket in ["sway.sock", "dbus"] {
        tokio::net::UnixStream::connect(run.join(socket))
            .await
            .unwrap();
    }
    closing.await;

    let log = std::fs::read_to_string(run.join("browser.log")).unwrap();
    assert!(log.contains("Handling shutdown for signal 15"), "{log}");
    let data = profile.path().join("user-data");
    let prefs: Value =
        serde_json::from_slice(&std::fs::read(data.join("Default/Preferences")).unwrap()).unwrap();
    assert!(matches!(
        prefs["profile"]["exit_type"].as_str(),
        Some("Normal" | "SessionEnded")
    ));
    for socket in ["sway.sock", "dbus"] {
        assert!(
            tokio::net::UnixStream::connect(run.join(socket))
                .await
                .is_err()
        );
    }
    let state: Value =
        serde_json::from_slice(&std::fs::read(data.join("Local State")).unwrap()).unwrap();
    assert!(state["profile"]["info_cache"]["Default"].is_object());

    let reopened = DesktopSession::start(config(profile.path(), &rt.path().join("b")))
        .await
        .unwrap();
    let agent = reopened.lease("fixture").unwrap();
    agent.navigate(&url).await.unwrap();
    assert_eq!(
        agent.eval("c.textContent").await.unwrap(),
        "flush=worker-active"
    );
    reopened.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_after_a_login_is_a_clean_exit_that_keeps_the_login() {
    if !headful() {
        return;
    }
    let url = serve_login().await;
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    a.navigate(&url).await.unwrap();
    a.fill("input[name=email]", "person@example.com")
        .await
        .unwrap();
    a.fill("input[name=password]", "pw-123456").await.unwrap();
    a.press("Enter").await.unwrap();
    expect_url(&a, &format!("{url}login")).await;
    // The "Save password?" bubble is open now; closing must not crash.
    desk.close().await;
    let prefs: Value = serde_json::from_slice(
        &std::fs::read(profile.path().join("user-data/Default/Preferences")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        prefs["profile"]["exit_type"], "Normal",
        "{}",
        prefs["profile"]
    );
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("b")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    a.navigate(&url).await.unwrap();
    assert_eq!(a.eval("c.textContent").await.unwrap(), "session=signed-in");
    desk.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn supervisor_observes_live_properties_without_agent_access_or_input() {
    if !headful() {
        return;
    }
    let url = serve().await;
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let session = DesktopSession::start(config(profile.path(), &runtime.path().join("handoff")))
        .await
        .unwrap();
    let a = session.lease("agent-a").unwrap();
    a.navigate(&url).await.unwrap();
    let snapshot = a.snapshot().await.unwrap();
    let next = ref_of(&snapshot, "link \"Next\"");
    a.fill("#q", "").await.unwrap();
    let mut cdp = observer(&a, profile.path()).await;
    eval(
        &mut cdp,
        r#"(() => {
        document.querySelector('#q').value = 'private-live-value';
        const token = document.createElement('input'); token.id = 'token';
        token.name = 'proof'; token.type = 'hidden'; token.value = 'private-token';
        document.body.append(token);
        const area = document.createElement('textarea'); area.id = 'area';
        area.value = 'private-area'; document.body.append(area);
        window.inputEvents = 0;
        document.addEventListener('input', () => window.inputEvents++);
        document.addEventListener('change', () => window.inputEvents++);
        // Poison the page world; the fixed reader must use isolated intrinsics.
        HTMLInputElement.prototype.checkVisibility = () => { throw Error('page override'); };
        return true;
    })()"#,
    )
    .await;
    let before = eval(
        &mut cdp,
        "[document.hasFocus(), document.activeElement.id, window.keys.length, window.inputEvents]",
    )
    .await;
    session.gate().take(None).await.unwrap();
    let h = session.handoff("agent-a").unwrap();
    assert!(matches!(
        a.current_url().await,
        Err(Error::HumanInControl { .. })
    ));
    assert!(matches!(
        a.eval("1").await,
        Err(Error::HumanInControl { .. })
    ));
    assert!(matches!(
        a.snapshot().await,
        Err(Error::HumanInControl { .. })
    ));
    assert!(matches!(
        a.fill("#q", "blocked").await,
        Err(Error::HumanInControl { .. })
    ));
    assert!(matches!(
        a.key("Return").await,
        Err(Error::HumanInControl { .. })
    ));
    let first = h.observe(&["#q", "#token", "#missing"]).await.unwrap();
    let e = first.evidence();
    assert_eq!(e.url, url);
    assert!(!e.truncated);
    for id in ["q", "token", "area"] {
        assert!(e.forms.iter().find(|f| f.id == id).unwrap().value_nonempty);
    }
    assert!(e.selectors[0].matched && e.selectors[0].visible);
    assert!(e.selectors[1].matched && !e.selectors[1].visible);
    assert!(!e.selectors[2].matched && !e.selectors[2].visible);
    assert!(!serde_json::to_string(e).unwrap().contains("private-"));
    assert_eq!(eval(&mut cdp, "[document.hasFocus(), document.activeElement.id, window.keys.length, window.inputEvents]").await, before);
    assert!(h.observe(&["["]).await.is_err()); // syntax failure is not absent evidence
    drop(first);
    // Navigate to another challenged document via the fixture's human connection.
    let second_url = format!("{url}?second=1");
    cdp.call("Page.navigate", json!({"url":second_url}))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if eval(&mut cdp, "location.href + ':' + document.readyState").await
            == format!("{second_url}:complete")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "fixture navigation did not settle"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second = h.observe(&["#q"]).await.unwrap();
    assert_eq!(second.evidence().url, second_url);
    assert!(second.evidence().selectors[0].matched); // URL change is not solve evidence
    assert!(matches!(
        a.current_url().await,
        Err(Error::HumanInControl { .. })
    ));
    drop(second);
    eval(&mut cdp, "document.querySelector('#q').remove(); true").await;
    let solved = h.observe(&["#q"]).await.unwrap();
    assert!(!solved.evidence().selectors[0].matched);
    solved.complete().unwrap();
    assert_eq!(
        session.gate().take_hand_back(),
        Some(agent_workstation::HandBack::Confirmed)
    );
    assert_eq!(a.current_url().await.unwrap(), second_url);
    // A navigation, not the supervisor reader, invalidated the old ordinary ref.
    assert!(matches!(
        a.click(next.as_str()).await,
        Err(Error::StaleRef(_))
    ));
    session.gate().take(None).await.unwrap();
    let old = session
        .handoff("agent-a")
        .unwrap()
        .observe(&[])
        .await
        .unwrap();
    session.gate().release(None);
    session.gate().take(None).await.unwrap();
    assert!(matches!(old.complete(), Err(Error::StaleHandoff)));
    let current = session
        .handoff("agent-a")
        .unwrap()
        .observe(&[])
        .await
        .unwrap();
    session.close().await;
    assert!(matches!(current.complete(), Err(Error::Closed)));
    assert!(matches!(h.observe(&[]).await, Err(Error::Closed)));
}

/// The actual takeover page must never prescribe an action hidden from its holder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_exit_guidance_follows_the_holder_without_restarting() {
    if !headful() {
        return;
    }
    use agent_workstation::browser::Web;

    let viewer = tempfile::tempdir().unwrap();
    let executable =
        std::env::var("AGENT_WORKSTATION_BROWSER").unwrap_or_else(|_| "/usr/bin/chromium".into());
    let mut command = tokio::process::Command::new(executable);
    command.args([
        "--headless",
        "--remote-debugging-port=0",
        "--disable-dev-shm-usage",
    ]);
    if let Ok(extra) = std::env::var("AGENT_WORKSTATION_BROWSER_ARGS") {
        command.args(extra.split_whitespace());
    }
    let mut viewer_process = command
        .arg(format!("--user-data-dir={}", viewer.path().display()))
        .arg("about:blank")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let port_file = viewer.path().join("DevToolsActivePort");
    // Chromium can create the file before writing either line. Wait for a
    // complete endpoint and a successful DevTools handshake, not existence.
    let mut web = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(status) = viewer_process
                .try_wait()
                .expect("read viewer process status")
            {
                panic!("viewer exited before DevTools was ready: {status}");
            }
            if let Ok(content) = std::fs::read_to_string(&port_file) {
                let mut lines = content.lines();
                if let (Some(port), Some(path)) = (lines.next(), lines.next())
                    && let Ok(port) = port.parse::<u16>()
                    && port != 0
                    && path.starts_with("/devtools/browser/")
                    && let Ok(web) = Web::connect(&format!("ws://127.0.0.1:{port}{path}")).await
                {
                    break web;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("viewer DevTools endpoint not ready");

    for human_first in [false, true] {
        let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut cfg = config(profile.path(), &rt.path().join("a"));
        cfg.takeover = Some(Default::default());
        cfg.human_idle_timeout = None;
        let desk = DesktopSession::start(cfg).await.unwrap();
        let a = desk.lease("fixture").unwrap();
        a.navigate(&serve().await).await.unwrap();
        let mut cdp = observer(&a, profile.path()).await;
        let processes = cdp
            .call_in(
                None,
                "SystemInfo.getProcessInfo",
                json!({}),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let pid = processes["processInfo"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["type"] == "browser")
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        web.navigate(desk.takeover_url().unwrap().as_str())
            .await
            .unwrap();
        assert_eq!(
            web.eval("document.getElementById('browser-exited').hidden")
                .await
                .unwrap(),
            true
        );
        if human_first {
            desk.gate().take(None).await.unwrap();
        }
        // Kill only this disposable session's validated browser main process.
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
        assert!(String::from_utf8_lossy(&cmdline).contains(profile.path().to_str().unwrap()));
        assert!(
            tokio::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status()
                .await
                .unwrap()
                .success()
        );
        let expected = if human_first { "human" } else { "agent" };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let ready = web.eval(&format!(
                    "!document.getElementById('browser-exited').hidden && !document.getElementById('browser-exited-{expected}').hidden"
                )).await.unwrap();
                if ready == true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        let ui = web.eval("({text:document.getElementById('browser-exited').innerText,handback:!document.getElementById('handback').hidden && !document.getElementById('handback').disabled,human:!document.getElementById('browser-exited-human').hidden,agent:!document.getElementById('browser-exited-agent').hidden})").await.unwrap();
        assert_eq!(ui["handback"], human_first, "{ui}");
        assert_eq!(ui["human"], human_first, "{ui}");
        assert_eq!(ui["agent"], !human_first, "{ui}");
        let text = ui["text"].as_str().unwrap();
        assert!(text.contains("will not restart automatically"), "{ui}");
        assert_eq!(text.contains("Hand back"), human_first, "{ui}");
        assert_eq!(
            text.contains("Your control has not been handed back"),
            human_first,
            "{ui}"
        );
        assert_eq!(
            matches!(
                desk.gate().holder(),
                agent_workstation::gate::Holder::Human { .. }
            ),
            human_first
        );
        println!("BROWSER_EXIT holder={expected} {ui}");
        if human_first {
            assert!(!desk.close_if_agent().await);
            web.eval("document.getElementById('handback').click(); document.getElementById('note').value='browser stopped'; document.getElementById('note-dlg').close('ok'); true").await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while matches!(
                    desk.gate().holder(),
                    agent_workstation::gate::Holder::Human { .. }
                ) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            // The SSE hand-back transition also replaces the guidance in-place.
            tokio::time::timeout(Duration::from_secs(5), async {
                while web.eval("document.getElementById('browser-exited-agent').hidden || !document.getElementById('handback').hidden").await.unwrap() == true {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.unwrap();
        }
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        assert!(desk.close_if_agent().await);
    }
    viewer_process.kill().await.unwrap();
}

#[tokio::test]
async fn detaching_viewer_preserves_live_browser_and_revokes_old_credentials() {
    if !headful() {
        return;
    }
    use futures::StreamExt;
    use tower::ServiceExt;

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");
    let profile = dir.path().join("profile");
    let session = DesktopSession::start(config(&profile, &runtime))
        .await
        .unwrap();
    let agent = session.lease("fixture").unwrap();
    let url = serve().await;
    agent.navigate(&url).await.unwrap();
    let before = agent.tabs().await.unwrap();
    agent
        .eval("window.testState = 'solved-42'; document.title = 'Changed'")
        .await
        .unwrap();

    session.start_takeover(Default::default()).await.unwrap();
    let old = session.takeover_url().unwrap();
    let old_addr = session.takeover_addr().unwrap();
    let old_router = session.takeover_router().unwrap();
    let rfb = format!("ws://{old_addr}/ws?{}", old.query().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(rfb).await.unwrap();
    let frame = ws.next().await.unwrap().unwrap();
    let tokio_tungstenite::tungstenite::Message::Binary(frame) = frame else {
        panic!("expected a desktop keyframe");
    };
    assert_eq!(&frame[..4], &[0; 4]); // first frame sequence
    session.gate().take(None).await.unwrap();
    assert!(matches!(
        agent.eval("window.testState").await,
        Err(Error::HumanInControl { .. })
    ));

    assert!(session.detach_takeover(Some("done".into())).await);
    assert!(!session.detach_takeover(None).await);
    assert!(session.takeover_status().browser_running);
    assert!(session.takeover_url().is_none());
    assert!(tokio::net::TcpStream::connect(old_addr).await.is_err());
    let terminal = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .unwrap();
    assert!(!matches!(terminal, Some(Ok(msg)) if !msg.is_close()));
    assert_eq!(
        agent
            .eval("[window.testState, document.title]")
            .await
            .unwrap(),
        json!(["solved-42", "Changed"])
    );

    session.start_takeover(Default::default()).await.unwrap();
    let new = session.takeover_url().unwrap();
    assert_ne!(old.query(), new.query());
    let old_take = || {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!("/take?{}", old.query().unwrap()))
            .body(axum::body::Body::empty())
            .unwrap()
    };
    assert_eq!(old_router.oneshot(old_take()).await.unwrap().status(), 410);
    assert_eq!(
        session
            .takeover_router()
            .unwrap()
            .oneshot(old_take())
            .await
            .unwrap()
            .status(),
        403
    );
    let after = agent.tabs().await.unwrap();
    assert_eq!(
        (&after[0].id, &after[0].url),
        (&before[0].id, &before[0].url)
    );
    assert_eq!(agent.eval("window.testState").await.unwrap(), "solved-42");
    let new_addr = session.takeover_addr().unwrap();
    session.close().await;
    assert!(!session.takeover_status().browser_running);
    assert!(session.takeover_url().is_none());
    assert!(tokio::net::TcpStream::connect(new_addr).await.is_err());
    assert!(matches!(
        session.start_takeover(Default::default()).await,
        Err(Error::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_input_upload() {
    if !headful() {
        return;
    }
    let (profile, rt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let desk = DesktopSession::start(config(profile.path(), &rt.path().join("a")))
        .await
        .unwrap();
    let a = desk.lease("agent-a").unwrap();
    a.navigate(&serve().await).await.unwrap();
    let mut obs = observer(&a, profile.path()).await;
    eval(&mut obs, r#"document.body.innerHTML = '<input id="single" type="file" aria-label="Upload document"><input id="many" type="FILE" multiple><input id="text">'; window.changes = 0; single.addEventListener('change', () => changes++);"#).await;
    let files = [rt.path().join("first.txt"), rt.path().join("second.txt")];
    std::fs::write(&files[0], "one").unwrap();
    std::fs::write(&files[1], "two").unwrap();
    let snap = a.snapshot().await.unwrap();
    let short = ref_of(&snap, "Upload document");
    let qualified = format!("@{}:{}", snap.id, short.trim_start_matches('@'));
    a.set_file_input_files(&qualified, &files[..1])
        .await
        .unwrap();
    a.set_file_input_files(&short, &files[1..]).await.unwrap();
    assert_eq!(
        eval(
            &mut obs,
            "[single.files[0].name, single.files[0].size, changes]"
        )
        .await,
        json!(["second.txt", 3, 2])
    );
    a.set_file_input_files("#many", &files).await.unwrap();
    assert_eq!(
        eval(&mut obs, "Array.from(many.files, f => f.name)").await,
        json!(["first.txt", "second.txt"])
    );
    assert!(matches!(
        a.set_file_input_files("#single", &files).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        a.set_file_input_files("#text", &files[..1]).await,
        Err(Error::InvalidInput(_))
    ));
    let link = rt.path().join("link.txt");
    std::os::unix::fs::symlink(&files[0], &link).unwrap();
    assert!(matches!(
        a.set_file_input_files("#many", &[link]).await,
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        a.set_file_input_files("#many", &[rt.path().to_owned()])
            .await,
        Err(Error::InvalidInput(_))
    ));
    a.snapshot().await.unwrap();
    assert!(matches!(
        a.set_file_input_files(&qualified, &files[..1]).await,
        Err(Error::StaleRef(_))
    ));
    desk.close().await;
}

#[tokio::test]
async fn manages_unpackaged_extension_and_respects_control_gate() {
    if !headful() {
        return;
    }
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let extension = tempfile::tempdir().unwrap();
    std::fs::write(
        extension.path().join("manifest.json"),
        r#"{"manifest_version":3,"name":"Extension fixture","version":"1.0"}"#,
    )
    .unwrap();
    let mut cfg = config(profile.path(), runtime.path());
    cfg.browser.enable_extension_debugging();
    let desk = DesktopSession::start(cfg).await.unwrap();
    let a = desk.lease("first").unwrap();
    let id = a
        .load_unpacked_extension(extension.path(), true)
        .await
        .unwrap();
    let mut observer = browser_observer(profile.path()).await;
    let installed = observer
        .call("Extensions.getExtensions", json!({}))
        .await
        .unwrap();
    assert!(
        installed["extensions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ext| ext["id"] == id)
    );

    desk.gate().take(None).await.unwrap();
    assert!(matches!(
        a.load_unpacked_extension(extension.path(), false).await,
        Err(Error::HumanInControl { .. })
    ));
    assert!(matches!(
        a.uninstall_extension(&id).await,
        Err(Error::HumanInControl { .. })
    ));
    desk.gate().release(None);
    assert!(a.clone().release());
    assert!(matches!(
        a.load_unpacked_extension(extension.path(), false).await,
        Err(Error::Refused(_))
    ));
    assert!(matches!(
        a.uninstall_extension(&id).await,
        Err(Error::Refused(_))
    ));
    let b = desk.lease("second").unwrap();
    assert!(matches!(
        a.uninstall_extension(&id).await,
        Err(Error::Leased { .. })
    ));
    b.uninstall_extension(&id).await.unwrap();
    b.uninstall_extension(&id).await.unwrap();
    let installed = observer
        .call("Extensions.getExtensions", json!({}))
        .await
        .unwrap();
    assert!(
        !installed["extensions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ext| ext["id"] == id)
    );
    desk.close().await;
}

#[tokio::test]
async fn bounded_in_context_fetch_uses_profile_and_cancels_with_control() {
    if !headful() {
        return;
    }
    use axum::{
        Router,
        body::{Body, Bytes},
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Redirect},
        routing::get,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::Notify;
    const BINARY: &[u8] = &[0, 255, 128, 65];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let origin = format!("http://{address}");
    let unexpected = Arc::new(AtomicUsize::new(0));
    let stalled = Arc::new(Notify::new());
    let router = Router::new()
        .route(
            "/login",
            get(|| async {
                let mut headers = HeaderMap::new();
                for cookie in [
                    "strict=fixture; HttpOnly; Path=/; SameSite=Strict",
                    "lax=fixture; HttpOnly; Path=/; SameSite=Lax",
                ] {
                    headers.append(header::SET_COOKIE, cookie.parse().unwrap());
                }
                (headers, "signed in")
            }),
        )
        .route(
            "/start",
            get(|| async { (StatusCode::FOUND, [(header::LOCATION, "/binary")]) }),
        )
        .route(
            "/binary",
            get(|headers: HeaderMap| async move {
                let cookies = headers
                    .get(header::COOKIE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default();
                if !["strict=fixture", "lax=fixture"]
                    .iter()
                    .all(|name| cookies.split(';').any(|pair| pair.trim() == *name))
                {
                    return (StatusCode::UNAUTHORIZED, "sign in").into_response();
                }
                (
                    [
                        (header::CONTENT_TYPE, "application/octet-stream"),
                        (
                            header::CONTENT_DISPOSITION,
                            "attachment; filename=fixture.bin",
                        ),
                    ],
                    BINARY,
                )
                    .into_response()
            }),
        )
        .route(
            "/redirect",
            get(move || async move {
                Redirect::temporary(&format!("http://localhost:{}/outside", address.port()))
            }),
        )
        .route(
            "/outside",
            get({
                let unexpected = unexpected.clone();
                move || async move {
                    unexpected.fetch_add(1, Ordering::SeqCst);
                    "unexpected"
                }
            }),
        )
        .route(
            "/chunked",
            get(|| async {
                Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
                    Bytes::from_static(BINARY),
                )]))
            }),
        )
        .route(
            "/stall",
            get({
                let stalled = stalled.clone();
                move || async move {
                    stalled.notify_one();
                    std::future::pending::<&'static str>().await
                }
            }),
        );
    // A real navigation could preload a resource from the Link header before
    // the terminal headers arrive. A subresource fetch must not do so.
    let hints = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let early_origin = format!("http://{}", hints.local_addr().unwrap());
    let early = format!("{early_origin}/package");
    let hinted = format!("{origin}/outside");
    async fn read_request(socket: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut request = Vec::new();
        let mut chunk = [0; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                return request;
            }
            request.extend_from_slice(&chunk[..n]);
        }
        request
    }
    let hints_server = tokio::spawn(async move {
        // Chrome may preconnect; ignore an unused socket.
        loop {
            let (mut socket, _) = hints.accept().await.unwrap();
            if !read_request(&mut socket)
                .await
                .starts_with(b"GET /package ")
            {
                continue;
            }
            socket.write_all(format!(
                "HTTP/1.1 103 Early Hints\r\nLink: <{hinted}>; rel=preload; as=script\r\n\r\n\
                 HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
            ).as_bytes()).await.unwrap();
            socket.write_all(BINARY).await.unwrap();
            break;
        }
    });
    let broken = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broken_origin = format!("http://{}", broken.local_addr().unwrap());
    let broken_server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = broken.accept().await {
            tokio::spawn(async move {
                // Drop the socket after reading the request, without responding.
                read_request(&mut socket).await;
            });
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let sess = DesktopSession::start(config(profile.path(), runtime.path()))
        .await
        .unwrap();
    let agent = sess.lease("fetch").unwrap();
    let mut cdp = browser_observer(profile.path()).await;
    async fn target_count(cdp: &mut Cdp) -> usize {
        cdp.call("Target.getTargets", json!({"filter":[{}]}))
            .await
            .unwrap()["targetInfos"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|target| matches!(target["type"].as_str(), Some("page" | "other")))
            .count()
    }
    let tabs = target_count(&mut cdp).await;
    let hosts = ["127.0.0.1"];
    let timeout = Duration::from_secs(5);
    let start = format!("{origin}/start");
    let unauth = agent
        .fetch_in_context(&start, &origin, &hosts, 128, timeout)
        .await
        .unwrap();
    assert_eq!(unauth.status, 401);
    assert_eq!(unauth.body, b"sign in");
    agent.navigate(&format!("{origin}/login")).await.unwrap();
    let response = agent
        .fetch_in_context(&start, &origin, &hosts, BINARY.len(), timeout)
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, BINARY);
    assert_eq!(response.final_url, format!("{origin}/binary"));
    assert_eq!(
        response.content_type.as_deref(),
        Some("application/octet-stream")
    );
    let hints_response = agent
        .fetch_in_context(&early, &early_origin, &hosts, 128, timeout)
        .await
        .unwrap();
    assert_eq!(hints_response.status, 200);
    assert_eq!(hints_response.body, BINARY);
    hints_server.await.unwrap();
    assert_eq!(target_count(&mut cdp).await, tabs);
    for (path, limit) in [("/redirect", 128), ("/binary", 3), ("/chunked", 3)] {
        let error = agent
            .fetch_in_context(&format!("{origin}{path}"), &origin, &hosts, limit, timeout)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Refused(_)), "{path}: {error}");
        assert_eq!(target_count(&mut cdp).await, tabs);
    }
    let deadline = Duration::from_millis(500);
    let failure = agent
        .fetch_in_context(
            &format!("{broken_origin}/broken"),
            &broken_origin,
            &hosts,
            128,
            timeout,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(failure, Error::Protocol(ref reason) if reason == "in-context fetch network request failed"),
        "{failure}"
    );
    tokio::time::timeout(deadline, async {
        assert_eq!(agent.tabs().await.unwrap().len(), tabs);
        assert_eq!(agent.eval("21 * 2").await.unwrap(), json!(42));
        assert_eq!(target_count(&mut cdp).await, tabs);
    })
    .await
    .expect("live browser should recover from a network error within 500ms");
    broken_server.abort();
    let error = agent
        .fetch_in_context(&format!("{origin}/stall"), &origin, &hosts, 128, deadline)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Timeout(_)), "{error}");
    tokio::time::timeout(deadline, async {
        assert_eq!(agent.tabs().await.unwrap().len(), tabs);
        assert_eq!(agent.eval("21 * 2").await.unwrap(), json!(42));
        while target_count(&mut cdp).await != tabs {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("live browser and disposable target should recover within 500ms");
    // Drain the notification from the timeout case before testing revocation.
    tokio::time::timeout(timeout, stalled.notified())
        .await
        .unwrap();
    assert_eq!(unexpected.load(Ordering::SeqCst), 0);
    assert!(agent.read().await.unwrap().contains("signed in"));

    let stalled_url = format!("{origin}/stall");
    let (result, ()) = tokio::join!(
        agent.fetch_in_context(&stalled_url, &origin, &hosts, 128, timeout),
        async {
            tokio::time::timeout(timeout, stalled.notified())
                .await
                .unwrap();
            assert_eq!(target_count(&mut cdp).await, tabs + 1);
            assert!(sess.release("fetch"));
        }
    );
    assert!(matches!(result, Err(Error::Refused(_))));
    assert!(matches!(
        agent
            .fetch_in_context(&start, &origin, &hosts, 128, timeout)
            .await,
        Err(Error::Refused(_))
    ));
    tokio::time::timeout(timeout, async {
        while target_count(&mut cdp).await != tabs {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let agent = sess.lease("fetch").unwrap();
    let (result, ()) = tokio::join!(
        agent.fetch_in_context(&stalled_url, &origin, &hosts, 128, timeout),
        async {
            tokio::time::timeout(timeout, stalled.notified())
                .await
                .unwrap();
            sess.gate().take(None).await.unwrap();
        }
    );
    assert!(matches!(
        result,
        Err(Error::Refused(_) | Error::HumanInControl { .. })
    ));
    assert!(matches!(
        agent
            .fetch_in_context(&start, &origin, &hosts, 128, timeout)
            .await,
        Err(Error::HumanInControl { .. })
    ));
    tokio::time::timeout(timeout, async {
        while target_count(&mut cdp).await != tabs {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The disallowed host is actually reachable in this browser.
    sess.gate().release(None);
    agent
        .navigate(&format!("http://localhost:{}/outside", address.port()))
        .await
        .unwrap();
    assert_eq!(unexpected.load(Ordering::SeqCst), 1);
    sess.close().await;
    server.abort();
}

#[tokio::test]
async fn flattened_shadow_controls_remain_actionable_and_closed_roots_stay_private() {
    if !headful() {
        return;
    }
    let nested = serve_html(r#"<!doctype html><div id="host"></div><script>
        const root = host.attachShadow({mode:'open'});
        root.innerHTML = '<div id="nested"></div><div id="private"></div>';
        root.querySelector('#nested').attachShadow({mode:'open'}).innerHTML =
            '<input type="radio" aria-label="Frame radio">' +
            '<input type="checkbox" aria-label="Frame checkbox">' +
            '<button aria-label="Frame button">Run</button>' +
            '<input aria-label="Frame text" value="fixture-initial">' +
            '<span role="status">Ready</span>';
        const inner = root.querySelector('#nested').shadowRoot;
        inner.querySelector('button').onclick = e => {
            if (e.isTrusted) e.target.setAttribute('aria-pressed', 'true');
        };
        inner.querySelector('input[type=text], input:not([type])').oninput = e => {
            if (e.isTrusted && e.target.value === 'typed text') inner.querySelector('span').textContent = 'Typed';
        };
        const closed = root.querySelector('#private').attachShadow({mode:'closed'});
        const host2 = closed.appendChild(document.createElement('div'));
        host2.attachShadow({mode:'open'}).innerHTML = '<button>Closed internals</button>';
    </script>"#).await;
    let top = serve_html(format!(r#"<!doctype html><div id="host"></div>
        <iframe id="child" width="600" height="160" src="{nested}"></iframe>
        <script>host.attachShadow({{mode:'open'}}).innerHTML='<button aria-label="Page button">Click</button>';</script>"#)).await;
    // Force a cross-site renderer, not merely a different port.
    let top = top.replace("127.0.0.1", "localhost");
    let profile = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = config(profile.path(), runtime.path());
    cfg.browser.extra_args.push("--site-per-process".into());
    let sess = DesktopSession::start(cfg).await.unwrap();
    let a = sess.lease("test").unwrap();
    a.navigate(&top).await.unwrap();
    let snap = a.snapshot().await.unwrap();
    let radio = ref_of(&snap, "Frame radio");
    let checkbox = ref_of(&snap, "Frame checkbox");
    let button = ref_of(&snap, "Frame button");
    let text = ref_of(&snap, "Frame text");
    let _top_button = ref_of(&snap, "Page button");
    assert!(!snap.text.contains("Closed internals") && !snap.text.contains("fixture-initial"));
    assert!(matches!(
        a.resolve_top_document_ref(&radio).await,
        Err(Error::StaleRef(_))
    ));
    a.click(&radio).await.unwrap();
    a.click(&checkbox).await.unwrap();
    a.click(&button).await.unwrap();
    a.fill(&text, "typed text").await.unwrap();
    let fresh = a.snapshot().await.unwrap();
    assert!(
        fresh.text.contains("radio \"Frame radio\" [checked]"),
        "{}",
        fresh.text
    );
    assert!(
        fresh.text.contains("checkbox \"Frame checkbox\" [checked]"),
        "{}",
        fresh.text
    );
    assert!(
        fresh.text.contains("button \"Frame button\" [pressed]"),
        "{}",
        fresh.text
    );
    assert!(fresh.text.contains("Typed"), "{}", fresh.text);
    let text = ref_of(&fresh, "Frame text");
    a.eval("document.querySelector('#child').remove()")
        .await
        .unwrap();
    assert!(matches!(
        a.fill(&text, "wrong document").await,
        Err(Error::StaleRef(_))
    ));
    sess.close().await;
}
