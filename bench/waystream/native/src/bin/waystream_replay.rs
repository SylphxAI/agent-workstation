//! Measure the shipping candidate encoder on every captured compositor event.
use agent_workstation::waystream::{Damage, Raster, encode};
use serde_json::Value;
use std::io::{BufReader, Read, Write};
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = std::path::PathBuf::from(std::env::args_os().nth(1).ok_or("trace path")?);
    let meta: Value = serde_json::from_slice(&std::fs::read(input.join("trace.json"))?)?;
    let mut trace = BufReader::new(std::fs::File::open(input.join("frames.bgrx"))?);
    let mut out = std::io::BufWriter::new(std::fs::File::create(input.join("waystream.bin"))?);
    let (width, height) = (1920, 1080);
    let mut previous = vec![0; width * height * 4];
    let mut next = previous.clone();
    for (i, event) in meta["frames"]
        .as_array()
        .ok_or("missing frames")?
        .iter()
        .enumerate()
    {
        trace.read_exact(&mut next)?;
        let boxes: Vec<Damage> = event["damage"]
            .as_array()
            .ok_or("missing damage")?
            .iter()
            .map(|r| {
                let get = |i: usize| r[i].as_u64().unwrap() as usize;
                Damage {
                    x: get(0),
                    y: get(1),
                    width: get(2),
                    height: get(3),
                }
            })
            .collect();
        let raster = |pixels| Raster {
            width,
            height,
            pixels,
        };
        let cpu = || {
            let t = rustix::time::clock_gettime(rustix::time::ClockId::ProcessCPUTime);
            t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
        };
        let begin = Instant::now();
        let c0 = cpu();
        let payload = encode(
            (i != 0).then(|| raster(previous.as_chunks::<4>().0)),
            raster(next.as_chunks::<4>().0),
            Some(&boxes),
        )?
        .unwrap_or_default();
        let cpu = cpu() - c0;
        let ms = begin.elapsed().as_secs_f64() * 1000.;
        out.write_all(&(payload.len() as u32).to_le_bytes())?;
        out.write_all(&payload)?;
        println!(
            "{}",
            serde_json::json!({"index":i,"encode_cpu_ns":cpu,"encode_ms":ms,"bytes":payload.len(),"regime":event["regime"]})
        );
        std::mem::swap(&mut previous, &mut next);
    }
    out.flush()?;
    Ok(())
}
