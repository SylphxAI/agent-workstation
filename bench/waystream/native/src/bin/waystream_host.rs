//! Run the production takeover server against the benchmark's existing Wayland display.
use agent_workstation::{ControlGate, Takeover, TakeoverConfig};
use tokio::io::AsyncBufReadExt;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let socket = std::env::args_os().nth(1).ok_or("Wayland socket missing")?;
    let t = Takeover::start(TakeoverConfig::default(), socket.into(), ControlGate::new()).await?;
    println!("{}", t.url());
    let mut line = String::new();
    tokio::io::BufReader::new(tokio::io::stdin())
        .read_line(&mut line)
        .await?;
    t.shutdown().await;
    Ok(())
}
