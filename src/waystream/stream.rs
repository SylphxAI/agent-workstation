//! Capture-to-wire producer. Credit (not time) bounds unacknowledged frames;
//! Wayland accumulates damage while a viewer is applying its last updates.
use std::path::PathBuf;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use crate::{Error, Result, wayland::DamageCapture};

use super::{Raster, encode};

/// One caller-owned socket or relay transports these ordered messages as-is.
/// Its credit remains occupied until the receiver commits the pixels.
pub(crate) struct Update {
    pub(crate) payload: Vec<u8>,
    pub(crate) credit: OwnedSemaphorePermit,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) recovery_drops: u64,
}

type CaptureFrame = (usize, usize, Vec<super::Damage>);

trait Capture: Sized {
    async fn open(socket: PathBuf) -> Result<Self>;
    async fn next(&mut self, pixels: &mut Vec<u8>) -> Result<CaptureFrame>;
}

impl Capture for DamageCapture {
    async fn open(socket: PathBuf) -> Result<Self> {
        Self::open(socket).await
    }

    async fn next(&mut self, pixels: &mut Vec<u8>) -> Result<CaptureFrame> {
        self.next(pixels).await
    }
}

pub(crate) async fn produce(
    socket: PathBuf,
    credits: std::sync::Arc<Semaphore>,
    outgoing: mpsc::Sender<Update>,
) -> Result<()> {
    capture_updates::<DamageCapture>(socket, credits, outgoing).await
}

async fn capture_updates<C: Capture>(
    socket: PathBuf,
    credits: std::sync::Arc<Semaphore>,
    outgoing: mpsc::Sender<Update>,
) -> Result<()> {
    use crate::telemetry::{Event, Metrics};
    let mut capture = None;
    let mut recovery: Option<(Event, &'static str)> = None;
    let mut current = Vec::new();
    let mut previous = Vec::new();
    let mut size = (0, 0);
    loop {
        let credit = credits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Closed)?;
        let frame = async {
            if capture.is_none() {
                capture = Some(C::open(socket.clone()).await?);
            }
            capture
                .as_mut()
                .expect("capture opened")
                .next(&mut current)
                .await
        }
        .await;
        let (width, height, damage) = match frame {
            Ok(frame) => frame,
            Err(error) => {
                if let Some((mut event, code)) = recovery.take() {
                    event.mark("capture_retry_failed");
                    event.complete(
                        "terminal_failure",
                        Some(code),
                        Some("reopen_capture"),
                        Metrics {
                            frame_drops: Some(2),
                            ..Metrics::default()
                        },
                    );
                    return Err(error);
                }
                let mut event = Event::new("waystream_recovery");
                event.mark("capture_failed");
                recovery = Some((event, error.code()));
                capture = None;
                size = (0, 0); // Full keyframe, no dependency on the pre-failure raster.
                continue;
            }
        };
        let old_size = size;
        let (next, old, payload) = tokio::task::spawn_blocking(move || {
            let raster = |pixels, (width, height)| Raster {
                width,
                height,
                pixels,
            };
            let payload = encode(
                (old_size == (width, height))
                    .then(|| raster(previous.as_chunks::<4>().0, old_size)),
                raster(current.as_chunks::<4>().0, (width, height)),
                Some(&damage),
            )?;
            Ok::<_, std::io::Error>((current, previous, payload))
        })
        .await
        .map_err(|e| Error::Process(format!("encoder worker: {e}")))??;
        current = old;
        previous = next;
        size = (width, height);
        if let Some(payload) = payload {
            outgoing
                .send(Update {
                    payload,
                    credit,
                    width: width as u32,
                    height: height as u32,
                    recovery_drops: u64::from(recovery.is_some()),
                })
                .await
                .map_err(|_| Error::Closed)?;
            if let Some((mut event, code)) = recovery.take() {
                event.mark("keyframe_queued");
                event.complete(
                    "self_healed",
                    Some(code),
                    Some("reopen_capture"),
                    Metrics {
                        frame_drops: Some(1),
                        ..Metrics::default()
                    },
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StallingCapture {
        incarnation: usize,
        captured: bool,
    }
    static CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

    impl Capture for StallingCapture {
        async fn open(_: PathBuf) -> Result<Self> {
            Ok(Self {
                incarnation: CONNECTIONS.fetch_add(1, Ordering::Relaxed),
                captured: false,
            })
        }

        async fn next(&mut self, pixels: &mut Vec<u8>) -> Result<CaptureFrame> {
            if self.captured {
                if self.incarnation == 0 {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    return Err(Error::Timeout("synthetic capture stall".into()));
                }
                return std::future::pending().await;
            }
            self.captured = true;
            // The same pixels must still be emitted as a fresh keyframe on recovery.
            pixels.clear();
            pixels.extend_from_slice(&[11, 17, 23, 0]);
            Ok((
                1,
                1,
                vec![super::super::Damage {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }],
            ))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn capture_stall_reopens_once_and_rekeys_the_existing_stream() {
        let (tx, mut rx) = mpsc::channel(1);
        let task = tokio::spawn(capture_updates::<StallingCapture>(
            "fixture".into(),
            Arc::new(Semaphore::new(1)),
            tx,
        ));
        let first = rx.recv().await.unwrap();
        assert_eq!(first.recovery_drops, 0);
        let bytes = first.payload.clone();
        drop(first);
        let recovered = rx.recv().await.unwrap();
        assert_eq!(CONNECTIONS.load(Ordering::Relaxed), 2);
        assert_eq!(recovered.recovery_drops, 1);
        assert_eq!(recovered.payload, bytes);
        task.abort();
    }
}
