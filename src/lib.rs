//! One desktop per agent session.
//!
//! A [`DesktopSession`] is one headless Wayland compositor running exactly
//! one headful browser window with full native chrome. The agent works it
//! two ways that share one state:
//!
//! - **web operations** over the browser's loopback DevTools endpoint:
//!   navigate, accessibility snapshots with `@eN` refs bound to their
//!   document, CSS selectors, click, fill (secrets resolved by the caller and
//!   inserted without ever being returned), in-page keys, script evaluation,
//!   HTML, cookies, page screenshots, tabs;
//! - **desktop operations** through the Wayland output: screenshots of the
//!   whole desktop, pointer and keyboard input (held keys and modifiers
//!   included), the clipboard, native dialogs included.
//!
//! One agent principal at a time holds a session ([`DesktopSession::lease`]
//! returns its [`Agent`] view); any other gets [`Error::Leased`]. A person
//! takes over through an authenticated full-desktop stream in the browser. While they hold control every agent call returns
//! [`Error::HumanInControl`]; the agent resumes when they hand back.
//!
//! Configuration, secrets, profile directories and the proxy URL belong to
//! the caller. There is no global state; HTTP lives only in the takeover page
//! server and the optional daemon binary.

pub mod browser;
pub mod cdp;
pub mod cli;
#[cfg(target_os = "linux")]
pub mod compositor;
mod desktop;
mod error;
pub mod fingerprint;
pub mod gate;
mod handoff;
pub mod platform;
pub mod profile;
pub mod proxy;
mod secret;
pub mod session;
#[cfg(target_os = "linux")]
mod session_bus;
pub mod skills;
pub mod takeover;
pub mod telemetry;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod waystream;
pub mod webauthn;

pub use browser::{
    BrowserConfig, Cookie, InContextFetchResponse, Locator, PageImage, Snapshot, Tab,
    WEBMCP_DEFAULT_TIMEOUT_MS, WEBMCP_MAX_TIMEOUT_MS, WebAuthnCeremonyLease, WebMcpDiscovery,
    WebMcpResult, WebMcpTool,
};
pub use desktop::{
    Button, DesktopFallbackReason, DesktopFocus, DesktopRect, DesktopSnapshot, DesktopWindow,
    DesktopWindowRef, Frame, Input, SessionDesktopSnapshot,
};
pub use error::{Error, Result};
pub use fingerprint::{Fingerprint, FingerprintDefaults, RegionalOverrides};
pub use gate::{ControlGate, HandBack, Holder, Lease};
pub use handoff::{FormState, Handoff, HandoffObservation, PageEvidence, SelectorState};
pub use platform::{
    AdapterError, DesktopAction, DesktopNode, DesktopTree, MockPlatformAdapter, NodeRef,
    PlatformAdapter, PlatformCapabilities, TreeOptions, native_adapter,
};
pub use profile::Profile;
pub use proxy::Proxy;
pub use secret::{Secret, SecretResolver};
pub use session::{Agent, DesktopSession, MAX_HOLD, SessionConfig};
pub use takeover::{Takeover, TakeoverConfig, TakeoverStatus, TakeoverTarget};
pub use webauthn::{
    AuthenticatorProtocol, AuthenticatorTransport, DEFAULT_WEBAUTHN_CEREMONY_TIMEOUT,
    MAX_WEBAUTHN_CEREMONY_TIMEOUT, PasskeyCredential, VirtualAuthenticatorId,
    VirtualAuthenticatorOptions, WEBAUTHN_PROXY_EXTENSION_FLAG, WebAuthnCeremonyLeaseConfig,
    WebAuthnCeremonyOutcome, WebAuthnCeremonyScope, WebAuthnDenyReason, WebAuthnDomError,
    WebAuthnOperation, WebAuthnProxyRequest, WebAuthnProxyResponse, WebAuthnSigner,
    webauthn_signer,
};
