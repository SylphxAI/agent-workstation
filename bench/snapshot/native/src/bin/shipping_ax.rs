//! Run the real shipping full-snapshot implementation; one request line per sample.
use agent_workstation::browser::Web;
use std::io::{BufRead, Write};
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut web = Web::connect(&std::env::args().nth(1).ok_or("missing CDP endpoint")?).await?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "ready")?;
    out.flush()?;
    for request in std::io::stdin().lock().lines() {
        request?;
        let t = Instant::now();
        let snapshot = web.snapshot().await?;
        let elapsed_ms = t.elapsed().as_secs_f64() * 1_000.;
        let response = serde_json::json!({"elapsed_ms": elapsed_ms, "snapshot": snapshot});
        writeln!(out, "{response}")?;
        out.flush()?;
    }
    Ok(())
}
