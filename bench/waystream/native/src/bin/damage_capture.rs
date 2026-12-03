//! Capture compositor damage on this sandbox's wlroots screencopy protocol.
//! Exactly one request is outstanding; the compositor wakes it on damage.
use std::fs::File;
use std::io::{BufRead, BufWriter, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self as frame, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

type Rect = [u32; 4];
type Layout = (wl_shm::Format, u32, u32, u32);

#[derive(Default)]
struct State {
    layout: Option<Layout>,
    offered: bool,
    damage: Vec<Rect>,
    inverted: bool,
    ready: Option<Result<u64, &'static str>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_output::WlOutput);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        s: &mut Self,
        _: &ZwlrScreencopyFrameV1,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Buffer {
                format: WEnum::Value(fmt),
                width,
                height,
                stride,
            } => {
                s.layout = Some((fmt, width, height, stride));
            }
            frame::Event::BufferDone => s.offered = true,
            frame::Event::Damage {
                x,
                y,
                width,
                height,
            } => s.damage.push([x, y, width, height]),
            frame::Event::Flags {
                flags: WEnum::Value(f),
            } => {
                s.inverted = f.contains(frame::Flags::YInvert);
            }
            frame::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let ts = ((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo)) * 1_000_000_000
                    + u64::from(tv_nsec);
                s.ready = Some(Ok(ts));
            }
            frame::Event::Failed => s.ready = Some(Err("compositor capture failed")),
            _ => {}
        }
    }
}

fn cpu_ns() -> u64 {
    use rustix::time::{ClockId, clock_gettime};
    let t = clock_gettime(ClockId::ProcessCPUTime);
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// Refine compositor overdamage using the previous RGB pixels. Driven only by
/// ready, never a polling loop. Regions with unchanged RGB emit nothing.
fn refine(old: &[u8], new: &[u8], boxes: &[Rect], stride: usize) -> Vec<Rect> {
    boxes
        .iter()
        .filter_map(|&[x, y, w, h]| {
            let (mut l, mut r, mut top, mut bottom) = (w, 0, h, 0);
            for dy in 0..h {
                let start = ((y + dy) as usize * stride) + x as usize * 4;
                let end = start + w as usize * 4;
                let (a, b) = (&old[start..end], &new[start..end]);
                if a == b {
                    continue;
                }
                let differs = |(a, b): (&[u8], &[u8])| a[..3] != b[..3];
                if let Some(first) = a.chunks_exact(4).zip(b.chunks_exact(4)).position(differs) {
                    let last = a
                        .rchunks_exact(4)
                        .zip(b.rchunks_exact(4))
                        .position(differs)
                        .unwrap();
                    l = l.min(first as u32);
                    r = r.max(w - last as u32);
                    top = top.min(dy);
                    bottom = dy + 1;
                }
            }
            (bottom > top).then(|| [x + l, y + top, r - l, bottom - top])
        })
        .collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if cfg!(target_endian = "big") {
        return Err("benchmark requires little-endian SHM".into());
    }
    let arg = std::env::args().nth(1).ok_or("missing trace directory")?;
    let path = Path::new(&arg);
    let conn = Connection::connect_to_env()?;
    let (registry, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = registry.bind(&qh, 1..=1, ())?;
    let output: wl_output::WlOutput = registry.bind(&qh, 1..=4, ())?;
    let manager: ZwlrScreencopyManagerV1 = registry.bind(&qh, 3..=3, ())?;
    let mut trace = BufWriter::new(File::create(path.join("frames.bgrx"))?);
    let mut index = BufWriter::new(File::create(path.join("damage.jsonl"))?);
    let first = manager.capture_output(1, &output, &qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    let (fmt, w, h, stride) = state.layout.ok_or("no SHM offer")?;
    if !matches!(fmt, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888)
        || (w, h, stride) != (1920, 1080, 1920 * 4)
    {
        return Err(format!("unsupported SHM layout: {:?}", state.layout).into());
    }
    let size = (stride * h) as usize;
    let fd = rustix::fs::memfd_create("bench-damage", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, size as u64)?;
    let pool = shm.create_pool(fd.as_fd(), size as i32, &qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, stride as i32, fmt, &qh, ());
    let mut pixels = vec![0; size];
    let mut previous = vec![0; size];
    let file = File::from(fd);
    let mut trace_cpu = 0;
    let start_cpu = cpu_ns();
    let mut next = first;
    let mut frame_index = 0;
    loop {
        // Request once; block on the display fd or on a shutdown request. No buffer polling.
        if !state.offered || state.layout != Some((fmt, w, h, stride)) {
            return Err("output changed or SHM offer incomplete".into());
        }
        next.copy_with_damage(&buffer);
        let requested = Instant::now();
        while state.ready.is_none() {
            queue.dispatch_pending(&mut state)?;
            if state.ready.is_some() {
                break;
            }
            queue.flush()?;
            if let Some(guard) = queue.prepare_read() {
                let stdin = std::io::stdin();
                let mut fds = [
                    rustix::event::PollFd::from_borrowed_fd(
                        guard.connection_fd(),
                        rustix::event::PollFlags::IN,
                    ),
                    rustix::event::PollFd::new(&stdin, rustix::event::PollFlags::IN),
                ];
                let remaining = Duration::from_secs(30).saturating_sub(requested.elapsed());
                let timeout = rustix::event::Timespec {
                    tv_sec: remaining.as_secs() as _,
                    tv_nsec: remaining.subsec_nanos() as _,
                };
                if rustix::event::poll(&mut fds, Some(&timeout))? == 0 {
                    return Err("timed out waiting for compositor damage or shutdown".into());
                }
                if !fds[1].revents().is_empty() {
                    let mut line = String::new();
                    stdin.lock().read_line(&mut line)?;
                    let t = cpu_ns();
                    trace.flush()?;
                    index.flush()?;
                    trace_cpu += cpu_ns() - t;
                    println!(
                        "{}",
                        serde_json::json!({"trace_cpu_ns":trace_cpu, "total_cpu_ns":cpu_ns()-start_cpu})
                    );
                    return Ok(());
                }
                guard.read()?;
            }
        }
        let ns = state.ready.take().unwrap()?;
        if state.inverted {
            return Err("unexpected y-inverted headless output".into());
        }
        if state.damage.is_empty()
            || state.damage.iter().any(|&[x, y, rw, rh]| {
                rw == 0 || rh == 0 || x.saturating_add(rw) > w || y.saturating_add(rh) > h
            })
        {
            return Err(format!("invalid compositor damage: {:?}", state.damage).into());
        }
        next.destroy();
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut pixels, 0)?;
        let refined = if frame_index == 0 {
            state.damage.clone()
        } else {
            refine(&previous, &pixels, &state.damage, stride as usize)
        };
        let t = cpu_ns();
        trace.write_all(&pixels)?;
        writeln!(
            index,
            "{}",
            serde_json::json!({"idx": frame_index, "present_ns": ns,
            "damage": state.damage, "refined": refined})
        )?;
        trace_cpu += cpu_ns() - t;
        println!(
            "{}",
            serde_json::json!({"present_ns":ns, "trace_cpu_ns":trace_cpu})
        );
        std::io::stdout().flush()?;
        std::mem::swap(&mut previous, &mut pixels);
        frame_index += 1;
        state = State::default();
        next = manager.capture_output(1, &output, &qh, ());
        queue.roundtrip(&mut state)?;
    }
}

#[cfg(test)]
mod tests {
    use super::refine;

    #[test]
    fn ignores_padding_and_tightens_rgb_damage() {
        let old = [0; 48]; // 4 × 3 BGRX
        let mut new = old;
        new[3] = 255; // X byte is not color damage.
        new[20] = 1; // x=1, y=1
        new[42] = 1; // x=2, y=2
        assert_eq!(refine(&old, &new, &[[0, 0, 4, 3]], 16), vec![[1, 1, 2, 2]]);
        assert!(refine(&old, &new, &[[0, 0, 4, 1]], 16).is_empty());
    }
}
