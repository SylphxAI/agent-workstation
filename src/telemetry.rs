//! Payload-free W3C correlation and workstation wide events.
//!
//! The binary installs the stderr subscriber. Library hosts may install their
//! own subscriber and pass an inbound control-plane context with [Traceparent::scope].
use std::fmt;
use std::future::Future;
use std::time::Instant;

pub(crate) const TARGET: &str = "agent_workstation::wide_event";
const SCHEMA: &str = "workstation.wide_event.v1";
static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

tokio::task_local! { static PARENT: Option<Traceparent>; }

/// Validated W3C version-00 context. Arbitrary header text is never retained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Traceparent {
    trace_id: u128,
    span_id: u64,
    flags: u8,
}

impl Traceparent {
    /// Parse the supported, fixed-width W3C wire representation.
    pub fn parse(header: &str) -> Option<Self> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        let b = header.as_bytes();
        if b.len() != 55
            || &b[..3] != b"00-"
            || b[35] != b'-'
            || b[52] != b'-'
            || !b[3..35]
                .iter()
                .chain(&b[36..52])
                .chain(&b[53..])
                .copied()
                .all(hex)
        {
            return None;
        }
        let trace_id = u128::from_str_radix(&header[3..35], 16).ok()?;
        let span_id = u64::from_str_radix(&header[36..52], 16).ok()?;
        let flags = u8::from_str_radix(&header[53..], 16).ok()?;
        (trace_id != 0 && span_id != 0).then_some(Self {
            trace_id,
            span_id,
            flags,
        })
    }

    /// Inherit context for this future only. Spawned work must inherit explicitly.
    pub async fn scope<T>(parent: Option<Self>, future: impl Future<Output = T>) -> T {
        PARENT.scope(parent, future).await
    }

    #[doc(hidden)]
    pub fn current() -> Option<Self> {
        PARENT.try_with(|p| *p).ok().flatten()
    }
}

impl fmt::Display for Traceparent {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "00-{:032x}-{:016x}-{:02x}",
            self.trace_id, self.span_id, self.flags
        )
    }
}

/// Install the standalone binary's payload-free JSON stderr subscriber. The
/// worker queue is bounded; its cumulative loss counter rides the next event
/// (and a loss-only line on drain if the last enqueue was dropped).
///
/// This does not bridge the log facade or enable dependency tracing.
/// Call before starting the daemon; library hosts can use another subscriber.
pub fn init_stderr() -> std::io::Result<()> {
    use std::{
        io::Write,
        sync::{atomic::Ordering, mpsc},
    };
    use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt};

    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(256);
    std::thread::Builder::new().name("wide-events".into()).spawn(move || {
        let mut last_drop_receipt = 0;
        while let Ok(line) = rx.recv() {
            let mut out = std::io::stderr().lock();
            if out.write_all(&line).is_err() {
                // A failed stderr cannot report its own error. Count it for a later write.
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            // Serialize loss receipts in this single writer, including the final
            // overflow of a burst with no subsequent successful producer enqueue.
            let drops = DROPPED.load(Ordering::Relaxed);
            if drops != 0 && drops != last_drop_receipt
                && writeln!(out, "{{\"schema\":\"{SCHEMA}\",\"service\":\"agent-workstation\",\"action\":\"telemetry_queue\",\"telemetry_drops\":{drops}}}").is_ok()
            {
                last_drop_receipt = drops;
            }
        }
    })?;
    struct Line<'a>(&'a mpsc::SyncSender<Vec<u8>>);
    impl Write for Line<'_> {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.0.try_send(data.to_vec()).is_err() {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    struct Writer(mpsc::SyncSender<Vec<u8>>);
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Writer {
        type Writer = Line<'a>;
        fn make_writer(&'a self) -> Self::Writer {
            Line(&self.0)
        }
    }
    tracing_subscriber::registry()
        .with(filter_fn(|metadata| {
            metadata.is_event() && metadata.target() == TARGET
        }))
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .without_time()
                .flatten_event(true)
                .with_target(false)
                .with_current_span(false)
                .with_span_list(false)
                .with_writer(Writer(tx)),
        )
        .try_init()
        .map_err(std::io::Error::other)
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Metrics {
    pub(crate) snapshot_bytes: Option<usize>,
    pub(crate) dom_nodes: Option<usize>,
    pub(crate) frames: Option<u64>,
    pub(crate) frame_drops: Option<u64>,
    pub(crate) cdp_reconnects: Option<u64>,
    pub(crate) cdp_event_drops: Option<u64>,
    pub(crate) renderer_backend: Option<&'static str>,
    pub(crate) webgl2_status: Option<&'static str>,
    pub(crate) webgpu_status: Option<&'static str>,
}

/// Fixed-size, allocation-free recovery breadcrumbs. Never stores protocol
/// data or arbitrary application strings. Serialized only on anomalies.
#[derive(Debug, Default)]
pub(crate) struct Flight {
    entries: [&'static str; 4],
    next: usize,
}
impl Flight {
    pub(crate) fn push(&mut self, stage: &'static str) {
        self.entries[self.next] = stage;
        self.next = (self.next + 1) % self.entries.len();
    }
}
impl fmt::Display for Flight {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut comma = "";
        for stage in self.entries[self.next..]
            .iter()
            .chain(&self.entries[..self.next])
        {
            if !stage.is_empty() {
                write!(f, "{comma}{stage}")?;
                comma = ",";
            }
        }
        Ok(())
    }
}

/// One completion per measured unit; cancellation also gets a receipt.
#[derive(Debug)]
pub(crate) struct Event(Option<Active>);

#[derive(Debug)]
struct Active {
    action: &'static str,
    start: Instant,
    context: Traceparent,
    parent: Option<Traceparent>,
    flight: Flight,
}

impl Event {
    pub(crate) fn new(action: &'static str) -> Self {
        Self::under(action, Traceparent::current())
    }

    pub(crate) fn under(action: &'static str, parent: Option<Traceparent>) -> Self {
        if !tracing::event_enabled!(target: TARGET, tracing::Level::INFO) {
            return Self(None);
        }
        let mut random = [0u8; 24];
        let bytes = if parent.is_some() {
            &mut random[16..]
        } else {
            &mut random[..]
        };
        if getrandom::fill(bytes).is_err() {
            DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Self(None);
        }
        let context = Traceparent {
            trace_id: parent.map_or_else(
                || u128::from_be_bytes(random[..16].try_into().unwrap()).max(1),
                |p| p.trace_id,
            ),
            span_id: u64::from_be_bytes(random[16..].try_into().unwrap()).max(1),
            flags: parent.map_or(1, |p| p.flags),
        };
        Self(Some(Active {
            action,
            start: Instant::now(),
            context,
            parent,
            flight: Flight::default(),
        }))
    }

    pub(crate) fn context(&self) -> Option<Traceparent> {
        self.0.as_ref().map(|a| a.context)
    }

    pub(crate) fn mark(&mut self, step: &'static str) {
        if let Some(active) = &mut self.0 {
            active.flight.push(step);
        }
    }

    pub(crate) fn finish<T>(self, result: &crate::Result<T>, metrics: Metrics) {
        let (status, error) = match result {
            Ok(_) => ("ok", None),
            Err(e) => ("error", Some(e.code())),
        };
        self.complete(status, error, None, metrics);
    }

    pub(crate) fn complete(
        mut self,
        status: &'static str,
        error: Option<&'static str>,
        actuator: Option<&'static str>,
        metrics: Metrics,
    ) {
        if let Some(event) = self.0.take() {
            event.emit(status, error, actuator, metrics);
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        if let Some(event) = self.0.take() {
            event.emit("cancelled", Some("cancelled"), None, Metrics::default());
        }
    }
}

impl Active {
    fn emit(
        self,
        status: &'static str,
        error: Option<&'static str>,
        actuator: Option<&'static str>,
        m: Metrics,
    ) {
        let release = option_env!("AGENT_WORKSTATION_RELEASE_SHA")
            .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()));
        tracing::info!(target: TARGET,
            schema = SCHEMA,
            ts_utc = %chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
            trace_id = %format_args!("{:032x}", self.context.trace_id),
            span_id = %format_args!("{:016x}", self.context.span_id),
            parent_span_id = self.parent.as_ref().map(|p| format!("{:016x}", p.span_id)),
            release_sha = release.unwrap_or("unknown"),
            service = "agent-workstation",
            action = self.action,
            status, outcome_class = status, error_code = error,
            latency_ms = self.start.elapsed().as_secs_f64() * 1000.0,
            weight = 1.0_f32 as f64,
            actuator_action = actuator,
            flight_recorder_tail = error.filter(|_| self.flight.entries.iter().any(|e| !e.is_empty())).map(|_| tracing::field::display(&self.flight)),
            snapshot_bytes = m.snapshot_bytes, dom_nodes = m.dom_nodes, frames = m.frames,
            renderer_backend = m.renderer_backend, webgl2_status = m.webgl2_status, webgpu_status = m.webgpu_status,
            frame_drops = m.frame_drops, cdp_reconnects = m.cdp_reconnects,
            cdp_event_drops = m.cdp_event_drops,
            telemetry_drops = DROPPED.load(std::sync::atomic::Ordering::Relaxed),
        );
    }
}

pub(crate) fn fault(action: &'static str, error: &crate::Error) {
    Event::new(action).complete("error", Some(error.code()), None, Metrics::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_validates_and_rejects_non_wire_input() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(Traceparent::parse(valid).unwrap().to_string(), valid);
        assert!(Traceparent::parse(&valid.to_ascii_uppercase()).is_none());
        assert!(Traceparent::parse(&format!("{valid}-extra")).is_none());
        assert!(
            Traceparent::parse("00-00000000000000000000000000000000-00f067aa0ba902b7-01").is_none()
        );
        assert!(
            Traceparent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01").is_none()
        );
    }
}
