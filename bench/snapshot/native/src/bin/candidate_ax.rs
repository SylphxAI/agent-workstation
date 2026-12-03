//! Drive the shipping Rust API, timing capture, diff, and response serialization.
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
        let request = request?;
        let (op, args) = request.split_once(' ').unwrap_or((&request, ""));
        let t = Instant::now();
        let result = match op {
            "delta" => serde_json::to_string(&web.snapshot_delta(args).await?)?,
            "full" => serde_json::to_string(&web.snapshot().await?)?,
            "click" => { web.click(args).await?; "true".into() }
            "fill" => { let (reference, text) = args.split_once(' ').ok_or("missing fill text")?; web.fill(reference, text).await?; "true".into() }
            _ => return Err("invalid bench operation".into()),
        };
        let elapsed_ms = t.elapsed().as_secs_f64() * 1_000.;
        writeln!(out, "{{\"elapsed_ms\":{elapsed_ms},\"snapshot\":{result}}}")?;
        out.flush()?;
    }
    Ok(())
}
