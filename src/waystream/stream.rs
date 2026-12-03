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
}

pub(crate) async fn produce(
    socket: PathBuf,
    credits: std::sync::Arc<Semaphore>,
    outgoing: mpsc::Sender<Update>,
) -> Result<()> {
    let mut capture = DamageCapture::open(socket).await?;
    let mut current = Vec::new();
    let mut previous = Vec::new();
    let mut size = (0, 0);
    loop {
        let credit = credits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Closed)?;
        let (width, height, damage) = capture.next(&mut current).await?;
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
                })
                .await
                .map_err(|_| Error::Closed)?;
        }
    }
}
