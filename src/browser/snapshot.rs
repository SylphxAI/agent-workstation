//! One accessibility capture across the active tab's flattened frame targets.
use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use super::{INTERACTIVE, MAX_SNAPSHOT_LINES, NodeRef, STRUCTURAL, Snapshot, Web};
use crate::cdp::Cdp;
use crate::error::{Error, Result};

mod delta;
use delta::{DeltaHistory, Line, LineKey};
pub use delta::{Overlay, SnapshotDelta};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(super) struct Document {
    pub id: String,
    pub loader_id: String,
    pub url: String,
    #[serde(default)]
    parent_id: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Frame {
    pub document: Document,
    pub session: String,
    owner_session: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Frames {
    pub main: String,
    pub documents: Vec<Frame>,
}

impl Frames {
    pub fn get(&self, id: &str) -> Option<&Frame> {
        self.documents.iter().find(|f| f.document.id == id)
    }

    pub fn chain(&self, id: &str) -> Option<Vec<&Frame>> {
        let mut path = Vec::new();
        let mut frame = self.get(id)?;
        for _ in &self.documents {
            path.push(frame);
            if frame.document.id == self.main {
                return Some(path);
            }
            frame = self.get(frame.document.parent_id.as_deref()?)?;
        }
        None
    }
}

#[derive(Debug, Default)]
pub(super) struct Capture {
    configured: HashSet<String>,
    history: DeltaHistory,
    // Live document/backend identifiers remain stable while an overlay hides
    // their controls. Never recycle their ordinals within a history.
    ordinal: HashMap<(String, String, String, i64), usize>,
    next_ref: usize,
    main: Option<Frame>,
}

impl Capture {
    pub fn reset(&mut self) {
        self.history = DeltaHistory::default();
        self.main = None;
        self.ordinal.clear();
        self.next_ref = 0;
    }

    pub async fn sessions(&mut self, cdp: &mut Cdp) -> Result<Vec<(String, Option<String>)>> {
        let root = cdp.session_id().ok_or(Error::Closed)?.to_owned();
        loop {
            cdp.drain_events().await?;
            let children = cdp.iframe_sessions();
            // Top-level attachments also belong to past tabs. Retain the
            // setup bit until their CDP session is actually detached.
            self.configured.retain(|id| cdp.has_session(id));
            let mut sessions = vec![(root.clone(), None)];
            let mut index = 0;
            while let Some((parent, _)) = sessions.get(index) {
                let mut kids: Vec<_> = children.iter().filter(|(_, p)| *p == parent).collect();
                kids.sort_unstable();
                sessions.extend(kids.into_iter().map(|(s, p)| (s.clone(), Some(p.clone()))));
                index += 1;
            }
            let needed: Vec<_> = sessions
                .iter()
                .filter(|(s, _)| !self.configured.contains(s))
                .map(|(s, _)| {
                    (
                        s.as_str(),
                        "Target.setAutoAttach",
                        json!({
                            "autoAttach": true, "waitForDebuggerOnStart": false,
                            "flatten": true, "filter": [{"type": "iframe"}]
                        }),
                    )
                })
                .collect();
            if needed.is_empty() {
                return Ok(sessions);
            }
            cdp.read_batch(&needed).await?;
            self.configured
                .extend(needed.into_iter().map(|(s, _, _)| s.to_owned()));
        }
    }

    pub async fn frames(&mut self, cdp: &mut Cdp) -> Result<Frames> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Tree {
            frame: Document,
            #[serde(default)]
            child_frames: Vec<Tree>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reply {
            frame_tree: Tree,
        }

        let sessions = self.sessions(cdp).await?;
        let batch: Vec<_> = sessions
            .iter()
            .map(|(s, _)| (s.as_str(), "Page.getFrameTree", json!({})))
            .collect();
        let mut documents = Vec::new();
        let mut seen = HashSet::new();
        for (raw, (session, parent)) in cdp.read_batch(&batch).await?.iter().zip(&sessions) {
            let tree = parse::<Reply>(raw)?.frame_tree;
            let mut stack = vec![(tree, parent.clone())];
            while let Some((t, owner_session)) = stack.pop() {
                if t.frame.loader_id.is_empty() || !seen.insert(t.frame.id.clone()) {
                    return Err(changed());
                }
                documents.push(Frame {
                    document: t.frame,
                    session: session.clone(),
                    owner_session,
                });
                stack.extend(
                    t.child_frames
                        .into_iter()
                        .rev()
                        .map(|child| (child, Some(session.clone()))),
                );
            }
        }
        if self.sessions(cdp).await? != sessions {
            return Err(changed());
        }
        let main = documents[0].document.id.clone();
        Ok(Frames { main, documents })
    }

    async fn read(&mut self, cdp: &mut Cdp, frames: &Frames) -> Result<Outline> {
        let mut requests = Vec::new();
        let mut session_dom = HashMap::new();
        let mut indexes = Vec::new();
        for f in &frames.documents {
            let ax = requests.len();
            requests.push((
                f.session.as_str(),
                "Accessibility.getFullAXTree",
                json!({"frameId":f.document.id}),
            ));
            session_dom.entry(f.session.as_str()).or_insert_with(|| {
                let i = requests.len();
                requests.push((
                    f.session.as_str(),
                    "DOMSnapshot.captureSnapshot",
                    json!({"computedStyles":[]}),
                ));
                i
            });
            let owner = f.owner_session.as_deref().map(|s| {
                let i = requests.len();
                requests.push((s, "DOM.getFrameOwner", json!({"frameId":f.document.id})));
                i
            });
            indexes.push((ax, owner));
        }
        let result = cdp.read_batch(&requests).await?;
        let mut dom: HashMap<_, _> = HashMap::new();
        for (s, i) in session_dom {
            dom.insert(s, parse::<DomSnapshot<'_>>(&result[i])?.open_nodes()?);
        }
        let mut trees = Vec::new();
        let mut owners = HashMap::new();
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Owner {
            backend_node_id: i64,
        }
        for (f, (ax, owner)) in frames.documents.iter().zip(indexes) {
            if let Some(i) = owner {
                let parent = f
                    .document
                    .parent_id
                    .as_deref()
                    .and_then(|id| frames.get(id))
                    .ok_or_else(changed)?;
                if f.owner_session.as_deref() != Some(&parent.session) {
                    return Err(changed());
                }
                let key = (
                    parent.document.id.as_str(),
                    parse::<Owner>(&result[i])?.backend_node_id,
                );
                if owners.insert(key, trees.len()).is_some() {
                    return Err(changed());
                }
            }
            let ax = parse::<AxTree<'_>>(&result[ax])?;
            let allowed = dom
                .get(f.session.as_str())
                .and_then(|d| d.get(f.document.id.as_str()))
                .ok_or_else(changed)?;
            trees.push(Tree { f, allowed, ax });
        }
        if &self.frames(cdp).await? != frames {
            return Err(changed());
        }
        self.ordinal.retain(|(session, id, loader, backend), _| {
            frames.get(id).is_some_and(|f| {
                &f.session == session
                    && &f.document.loader_id == loader
                    && dom
                        .get(session.as_str())
                        .and_then(|d| d.get(id))
                        .is_some_and(|n| n.open.contains(backend))
            })
        });
        let mut outline = render(&trees, &owners, &mut self.ordinal, &mut self.next_ref);
        outline.dom_nodes = dom
            .values()
            .flat_map(|d| d.values())
            .map(|n| n.open.len() + n.closed.len())
            .sum();
        Ok(outline)
    }
}

fn changed() -> Error {
    Error::StaleRef("browser frames changed; take a new snapshot".into())
}

fn parse<'a, T: Deserialize<'a>>(raw: &'a RawValue) -> Result<T> {
    serde_json::from_str(raw.get())
        .map_err(|_| Error::protocol("unexpected Chromium snapshot response"))
}

#[derive(Deserialize)]
struct Scalar<'a> {
    #[serde(default, borrow)]
    value: std::borrow::Cow<'a, str>,
}

#[derive(Deserialize)]
struct Property<'a> {
    name: &'a str,
    value: PropertyValue<'a>,
}

#[derive(Deserialize)]
struct PropertyValue<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default)]
    value: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AxNode<'a> {
    node_id: &'a str,
    #[serde(default)]
    child_ids: Vec<&'a str>,
    ignored: bool,
    #[serde(default, borrow)]
    role: Option<Scalar<'a>>,
    #[serde(default, borrow)]
    name: Option<Scalar<'a>>,
    #[serde(default, borrow)]
    properties: Vec<Property<'a>>,
    #[serde(rename = "backendDOMNodeId")]
    backend: Option<i64>,
}

#[derive(Deserialize)]
struct AxTree<'a> {
    #[serde(borrow)]
    nodes: Vec<AxNode<'a>>,
}

#[derive(Deserialize)]
struct DomSnapshot<'a> {
    #[serde(borrow)]
    strings: Vec<std::borrow::Cow<'a, str>>,
    documents: Vec<DomDocument>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomDocument {
    frame_id: usize,
    nodes: DomNodes,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DomNodes {
    backend_node_id: Vec<i64>,
    parent_index: Vec<isize>,
    shadow_root_type: SparseStrings,
}

#[derive(Deserialize)]
struct SparseStrings {
    index: Vec<usize>,
    value: Vec<usize>,
}

impl<'a> DomSnapshot<'a> {
    fn open_nodes(&self) -> Result<HashMap<String, DomVisibility>> {
        let mut result = HashMap::new();
        let invalid = || Error::protocol("unexpected Chromium shadow ancestry");
        for doc in &self.documents {
            let n = &doc.nodes;
            if n.backend_node_id.len() != n.parent_index.len()
                || n.shadow_root_type.index.len() != n.shadow_root_type.value.len()
            {
                return Err(invalid());
            }
            let mut shadow = n
                .shadow_root_type
                .index
                .iter()
                .copied()
                .zip(n.shadow_root_type.value.iter().copied())
                .peekable();
            let mut hidden = Vec::with_capacity(n.parent_index.len());
            let mut visibility = DomVisibility::default();
            for (i, (&parent, &backend)) in
                n.parent_index.iter().zip(&n.backend_node_id).enumerate()
            {
                let closed = if shadow.peek().is_some_and(|(index, _)| *index == i) {
                    let (_, kind) = shadow.next().expect("peeked shadow node");
                    self.strings.get(kind).ok_or_else(invalid)? != "open"
                } else {
                    false
                };
                let inherited = if parent < 0 {
                    false
                } else {
                    *hidden.get(parent as usize).ok_or_else(invalid)?
                };
                hidden.push(closed || inherited);
                if !(closed || inherited) {
                    visibility.open.insert(backend);
                } else {
                    visibility.closed.insert(backend);
                }
            }
            if shadow.next().is_some() {
                return Err(invalid());
            }
            result.insert(
                self.strings
                    .get(doc.frame_id)
                    .ok_or_else(invalid)?
                    .to_string(),
                visibility,
            );
        }
        Ok(result)
    }
}

#[derive(Default)]
struct DomVisibility {
    open: HashSet<i64>,
    closed: HashSet<i64>,
}

struct Tree<'a> {
    f: &'a Frame,
    allowed: &'a DomVisibility,
    ax: AxTree<'a>,
}

#[derive(Default)]
struct Outline {
    lines: Vec<Line>,
    refs: HashMap<String, NodeRef>,
    modal: Option<LineKey>,
    dom_nodes: usize,
}

fn render(
    trees: &[Tree<'_>],
    owners: &HashMap<(&str, i64), usize>,
    ordinals: &mut HashMap<(String, String, String, i64), usize>,
    next: &mut usize,
) -> Outline {
    let mut outline = Outline::default();
    let index: Vec<HashMap<_, _>> = trees
        .iter()
        .map(|t| t.ax.nodes.iter().map(|n| (n.node_id, n)).collect())
        .collect();
    let Some(root) = trees[0].ax.nodes.first() else {
        return outline;
    };
    let mut stack = vec![(0, root, 0, false, "")];
    let mut seen = HashSet::new();
    while let Some((i, n, depth, in_field, parent_name)) = stack.pop() {
        // A logical AX node has one rendered placement, even if a stale or
        // malformed child pointer repeats it. Never follow an AX cycle.
        if !seen.insert((i, n.node_id)) {
            continue;
        }
        if outline.lines.len() == MAX_SNAPSHOT_LINES {
            outline.lines.push(Line {
                key: LineKey::Truncated,
                text: "… (truncated)".into(),
            });
            break;
        }
        let t = &trees[i];
        // Blink exposes closed roots in its AX tree. DOM ancestry is the
        // authority for traversal; do not emit names or refs inside them.
        if n.backend.is_some_and(|id| t.allowed.closed.contains(&id)) {
            continue;
        }
        let role = n.role.as_ref().map_or("", |r| r.value.as_ref());
        let name = n.name.as_ref().map_or("", |r| r.value.trim());
        let interactive = INTERACTIVE.contains(&role);
        let shown = !n.ignored
            && n.backend.is_none_or(|id| t.allowed.open.contains(&id))
            && (interactive
                || STRUCTURAL.contains(&role)
                || (role == "StaticText" && !in_field && !name.is_empty() && name != parent_name));
        let child_depth = depth + usize::from(shown);
        if shown {
            let f = t.f;
            let key = LineKey::Ax(
                f.document.id.clone(),
                f.document.loader_id.clone(),
                n.node_id.to_owned(),
            );
            let mut text = format!("{}- {role}", "  ".repeat(depth));
            if !name.is_empty() {
                text.push_str(&format!(
                    " {:?}",
                    name.chars().take(160).collect::<String>()
                ));
            }
            for (property, on, mixed) in [
                ("checked", " [checked]", Some(" [checked=mixed]")),
                ("selected", " [selected]", None),
                ("disabled", " [disabled]", None),
                ("expanded", " [expanded]", None),
                ("pressed", " [pressed]", Some(" [pressed=mixed]")),
            ] {
                if let Some(p) = n.properties.iter().find(|p| p.name == property) {
                    match (p.value.kind, p.value.value.map(RawValue::get), mixed) {
                        (_, Some("true"), _) | ("tristate", Some("\"true\""), Some(_)) => {
                            text.push_str(on)
                        }
                        ("tristate", Some("\"mixed\""), Some(token)) => text.push_str(token),
                        _ => {}
                    }
                }
            }
            if interactive && let Some(backend) = n.backend {
                let ordinal = ordinals
                    .entry((
                        f.session.clone(),
                        f.document.id.clone(),
                        f.document.loader_id.clone(),
                        backend,
                    ))
                    .or_insert_with(|| {
                        *next += 1;
                        *next
                    });
                let r = format!("e{ordinal}");
                text.push_str(&format!(" [@{r}]"));
                outline.refs.insert(
                    r,
                    NodeRef {
                        backend,
                        frame: f.document.id.clone(),
                        session: f.session.clone(),
                    },
                );
            }
            if role == "dialog"
                && n.properties
                    .iter()
                    .any(|p| p.name == "modal" && p.value.value.is_some_and(|v| v.get() == "true"))
            {
                outline.modal = Some(key.clone());
            }
            outline.lines.push(Line { key, text });
        }
        let in_field = in_field
            || matches!(role, "textbox" | "searchbox" | "spinbutton")
            || (role == "combobox"
                && n.properties.iter().any(|p| {
                    p.name == "editable"
                        && p.value.value.is_some_and(|v| v.get() == "\"plaintext\"")
                }));
        stack.extend(
            n.child_ids
                .iter()
                .rev()
                .filter_map(|id| index[i].get(id))
                .map(|&child| {
                    (
                        i,
                        child,
                        child_depth,
                        in_field,
                        if shown { name } else { parent_name },
                    )
                }),
        );
        if shown
            && role == "Iframe"
            && let Some(j) = n
                .backend
                .and_then(|id| owners.get(&(t.f.document.id.as_str(), id)))
                .copied()
            && let Some(root) = trees[j].ax.nodes.first()
        {
            stack.push((j, root, child_depth, false, ""));
        }
    }
    outline
}

impl Web {
    /// Capture the active tab, including visible nested frame targets and
    /// interactive controls in open shadow roots. The newest capture owns refs.
    pub async fn snapshot(&mut self) -> Result<Snapshot> {
        let event = super::Event::new("snapshot");
        let mut metrics = super::Metrics::default();
        let result = self.capture_snapshot().await.map(|(snapshot, outline)| {
            metrics.snapshot_bytes = Some(snapshot.text.len());
            metrics.dom_nodes = Some(outline.dom_nodes);
            self.capture
                .history
                .full(snapshot.id.clone(), outline.lines, outline.modal);
            snapshot
        });
        self.finish_action(event, &result, metrics).await;
        result
    }

    /// Capture an ordered edit relative to a caller's last snapshot. On an
    /// unknown base, return a full reset. The caller retains the full document
    /// beneath transient modal views, but only refs in the current view work.
    pub async fn snapshot_delta(&mut self, base: &str) -> Result<SnapshotDelta> {
        let event = super::Event::new("snapshot_delta");
        let mut metrics = super::Metrics::default();
        let result = self.capture_snapshot().await.map(|(snapshot, outline)| {
            metrics.dom_nodes = Some(outline.dom_nodes);
            let delta = self.capture.history.delta(
                base,
                snapshot,
                self.snapshots,
                outline.lines,
                outline.modal,
            );
            metrics.snapshot_bytes = Some(match &delta {
                SnapshotDelta::Full(snapshot) => snapshot.text.len(),
                SnapshotDelta::Edit { splice, .. } => {
                    splice.iter().map(|(_, _, text)| text.len()).sum()
                }
            });
            delta
        });
        self.finish_action(event, &result, metrics).await;
        result
    }

    async fn capture_snapshot(&mut self) -> Result<(Snapshot, Outline)> {
        self.refs = None;
        let frames = self.capture.frames(&mut self.cdp).await?;
        let root = &frames.documents[0];
        if self.capture.main.as_ref() != Some(root) {
            self.capture.reset();
            self.capture.main = Some(root.clone());
        }
        let mut outline = self.capture.read(&mut self.cdp, &frames).await?;
        self.snapshots += 1;
        let id = format!("{}-{}", self.nonce, self.snapshots);
        let snapshot = Snapshot {
            id: id.clone(),
            url: root.document.url.clone(),
            refs: outline.refs.len(),
            text: outline
                .lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        self.refs = Some(super::Refs {
            id,
            nodes: std::mem::take(&mut outline.refs),
            frames,
        });
        self.dropped = None;
        Ok((snapshot, outline))
    }
}
