use serde::Serialize;

use super::Snapshot;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum LineKey {
    Ax(String, String, String),
    Truncated,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Line {
    pub key: LineKey,
    pub text: String,
}

/// An accessibility snapshot or an ordered edit to the current view.
/// A full reset discards the remembered background. For an edit, apply the
/// overlay operation first, then the line splices from last to first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SnapshotDelta {
    /// A complete snapshot, also sent when the base does not match.
    Full(Snapshot),
    /// Changes relative to the supplied base ID. Wire revisions are numeric
    /// suffixes in the namespace of the full snapshot ID.
    Edit {
        /// New snapshot ID; only refs in this view are actionable.
        #[serde(rename = "r")]
        revision: u64,
        /// Required receiver revision.
        #[serde(rename = "b")]
        base_revision: u64,
        /// Open or close a transient overlay on a retained background.
        #[serde(rename = "o", skip_serializing_if = "Option::is_none")]
        overlay: Option<Overlay>,
        /// Splices: start line, number removed, replacement lines.
        #[serde(rename = "s", skip_serializing_if = "Vec::is_empty")]
        splice: Vec<(usize, usize, String)>,
    },
}

/// Stack operations for transient modal views. The background is never used
/// for ref resolution while the overlay is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Overlay {
    /// Retain the current outline and start a blank overlay outline.
    Push,
    /// Discard the overlay and restore its retained background.
    Pop,
}

#[derive(Debug, Default)]
pub(super) struct DeltaHistory {
    id: String,
    current: Vec<Line>,
    modal: Option<LineKey>,
    background: Option<Vec<Line>>,
}

impl DeltaHistory {
    pub fn full(&mut self, id: String, current: Vec<Line>, modal: Option<LineKey>) {
        *self = Self {
            id,
            current,
            modal,
            background: None,
        };
    }

    pub fn delta(
        &mut self,
        base: &str,
        snap: Snapshot,
        revision: u64,
        lines: Vec<Line>,
        modal: Option<LineKey>,
    ) -> SnapshotDelta {
        let base_revision = base.rsplit_once('-').and_then(|(_, n)| n.parse().ok());
        let Some(base_revision) = base_revision.filter(|_| self.id == base) else {
            self.full(snap.id.clone(), lines, modal);
            return SnapshotDelta::Full(snap);
        };
        let overlay = match (self.modal.is_some(), modal.is_some()) {
            (false, true) => {
                self.background = Some(std::mem::take(&mut self.current));
                Some(Overlay::Push)
            }
            (true, false) if self.background.is_some() => {
                self.current = self.background.take().expect("checked background");
                Some(Overlay::Pop)
            }
            _ => None,
        };
        let splice = edits(&self.current, &lines);
        self.id.clone_from(&snap.id);
        self.current = lines;
        self.modal = modal;
        SnapshotDelta::Edit {
            revision,
            base_revision,
            overlay,
            splice,
        }
    }
}

// Anchor on unchanged lines. Choose their longest ordered subsequence so
// insertions and deletions at different points don't retransmit the middle.
fn edits(old: &[Line], new: &[Line]) -> Vec<(usize, usize, String)> {
    use std::collections::HashMap;
    let positions: HashMap<_, _> = old
        .iter()
        .enumerate()
        .map(|(i, line)| (&line.key, i))
        .collect();
    let mut anchors = Vec::new();
    let mut tails: Vec<usize> = Vec::new();
    for (j, line) in new.iter().enumerate() {
        let Some(&i) = positions.get(&line.key).filter(|&&i| &old[i] == line) else {
            continue;
        };
        let end = tails.partition_point(|&k: &usize| {
            let (oi, _, _): (usize, usize, Option<usize>) = anchors[k];
            oi < i
        });
        anchors.push((i, j, end.checked_sub(1).map(|p| tails[p])));
        let k = anchors.len() - 1;
        if end == tails.len() {
            tails.push(k);
        } else {
            tails[end] = k;
        }
    }
    let mut ordered = vec![(old.len(), new.len())];
    let mut last = tails.last().copied();
    while let Some(k) = last {
        let (i, j, prev) = anchors[k];
        ordered.push((i, j));
        last = prev;
    }
    let mut splice = Vec::new();
    let (mut oi, mut nj) = (0, 0);
    for (i, j) in ordered.into_iter().rev() {
        if i != oi || j != nj {
            splice.push((
                oi,
                i - oi,
                new[nj..j]
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        (oi, nj) = (i + 1, j + 1);
    }
    splice
}
