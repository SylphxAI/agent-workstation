//! A raster update is a list of strips copied from its predecessor or replaced
//! with LZ4-compressed RGB. Scrolling is just a reference to prior rows.
const STRIP: usize = 64;
const MAX_EDGE: usize = 8192;

/// One compositor-space damage rectangle, with top-left origin.
#[derive(Clone, Copy, Debug)]
pub struct Damage {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// A tightly packed capture in top-down BGRX order. X is ignored.
#[derive(Clone, Copy, Debug)]
pub struct Raster<'a> {
    pub width: usize,
    pub height: usize,
    pub pixels: &'a [[u8; 4]],
}

impl<'a> Raster<'a> {
    fn row(self, x: usize, y: usize, w: usize) -> &'a [[u8; 4]] {
        let at = y * self.width + x;
        &self.pixels[at..at + w]
    }

    fn valid(self) -> bool {
        (1..=MAX_EDGE).contains(&self.width)
            && (1..=MAX_EDGE).contains(&self.height)
            && self.pixels.len() == self.width * self.height
    }
}

#[derive(Debug)]
struct Run {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    src: Option<usize>,
}

impl Run {
    fn extend(&mut self, next: &Self) -> bool {
        if self.x == next.x
            && self.w == next.w
            && self.y + self.h == next.y
            && self.src.map(|src| src + self.h) == next.src
        {
            self.h += next.h;
            true
        } else {
            false
        }
    }
}

fn matches(a: &[[u8; 4]], b: &[[u8; 4]]) -> bool {
    a == b || a.iter().zip(b).all(|(p, q)| p[..3] == q[..3])
}

// Cheap index, not an equality test. Most scrolling retains the previous
// offset, so index only on a miss, once per strip; verify RGB on every hit.
fn fingerprint(row: &[[u8; 4]]) -> u32 {
    let mut h = 0u32;
    for px in row.iter().step_by(4) {
        let value = u32::from_le_bytes(*px) & 0x00ff_ffff;
        h = h
            .rotate_left(5)
            .wrapping_add(value.wrapping_mul(0x9e37_79b9));
    }
    h
}

fn add_run(runs: &mut Vec<Run>, run: Run) {
    if !runs.last_mut().is_some_and(|last| last.extend(&run)) {
        runs.push(run);
    }
}

/// Encode one update against an exact predecessor (or a full key frame).
/// Pass `None` for damage if updates were coalesced and predecessor damage is
/// not known. Returns `None` for a true no-op, not for unencoded damage.
///
/// Wire: LE u16 width/height, LE u32 run count, then LE u16
/// x/y/w/h/source_y for each run (`65535` means literal). All literal BGR
/// triplets follow as a single LZ4 block, in run and row order.
pub fn encode(
    old: Option<Raster<'_>>,
    new: Raster<'_>,
    damage: Option<&[Damage]>,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::{Error, ErrorKind};
    if !new.valid() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid desktop raster",
        ));
    }
    let old = old.filter(|f| f.valid() && f.width == new.width && f.height == new.height);
    let mut runs = Vec::new();
    if let Some(old) = old {
        let mut dirty = vec![false; new.height];
        let mut index = Vec::new();
        for x in (0..new.width).step_by(STRIP) {
            let w = STRIP.min(new.width - x);
            let mut first = 0;
            let mut end = new.height;
            if let Some(boxes) = damage {
                dirty.fill(false);
                first = new.height;
                end = 0;
                for rect in boxes {
                    if rect.width == 0
                        || rect.height == 0
                        || rect.x >= x + w
                        || x >= rect.x.saturating_add(rect.width)
                    {
                        continue;
                    }
                    let a = rect.y.min(new.height);
                    let b = rect.y.saturating_add(rect.height).min(new.height);
                    dirty[a..b].fill(true);
                    first = first.min(a);
                    end = end.max(b);
                }
            }
            let mut offset = 0isize;
            index.clear();
            for (y, is_dirty) in dirty.iter().enumerate().take(end).skip(first) {
                if damage.is_some() && !is_dirty {
                    continue;
                }
                let pixels = new.row(x, y, w);
                if matches(old.row(x, y, w), pixels) {
                    continue;
                }
                let by_offset = y.checked_add_signed(offset).filter(|&src| {
                    src != y && src < old.height && matches(old.row(x, src, w), pixels)
                });
                let src = by_offset.or_else(|| {
                    if index.is_empty() {
                        index.extend(
                            (0..old.height).map(|src| (fingerprint(old.row(x, src, w)), src)),
                        );
                        index.sort_unstable();
                    }
                    let h = fingerprint(pixels);
                    let start = index.partition_point(|&(hash, _)| hash < h);
                    let end = index.partition_point(|&(hash, _)| hash <= h);
                    let goal = (y as isize + offset).max(0) as usize;
                    let split = index[start..end].partition_point(|&(_, src)| src < goal) + start;
                    // A miss safely becomes literal. Bound pathological hash clusters.
                    (split..end)
                        .take(4)
                        .chain((start..split).rev().take(4))
                        .map(|i| index[i].1)
                        .find(|&src| matches(old.row(x, src, w), pixels))
                });
                if let Some(src) = src {
                    offset = src as isize - y as isize;
                }
                add_run(&mut runs, Run { x, y, w, h: 1, src });
            }
        }
    } else {
        runs.push(Run {
            x: 0,
            y: 0,
            w: new.width,
            h: new.height,
            src: None,
        });
    }
    if runs.is_empty() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(8 + runs.len() * 10);
    out.extend_from_slice(&(new.width as u16).to_le_bytes());
    out.extend_from_slice(&(new.height as u16).to_le_bytes());
    out.extend_from_slice(&(runs.len() as u32).to_le_bytes());
    let mut needs_rgb = false;
    for run in &runs {
        needs_rgb |= run.src.is_none();
        for x in [
            run.x,
            run.y,
            run.w,
            run.h,
            run.src.unwrap_or(u16::MAX as usize),
        ] {
            out.extend_from_slice(&(x as u16).to_le_bytes());
        }
    }
    if needs_rgb {
        let mut rgb = Vec::new();
        for run in runs.iter().filter(|r| r.src.is_none()) {
            for y in run.y..run.y + run.h {
                for pixel in new.row(run.x, y, run.w) {
                    rgb.extend_from_slice(&pixel[..3]);
                }
            }
        }
        out.extend_from_slice(&lz4_flex::block::compress(&rgb));
    }
    Ok(Some(out))
}
