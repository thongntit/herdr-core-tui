//! Read-only view of Herdr Desktop's `herdr-app` layout document.
//!
//! The Desktop document is a whole-document CAS value owned by herdr-core. This
//! module deliberately does not write it: callers must retain the `version`
//! returned by `doc.get`, and a `doc.set` conflict requires a fresh read and a
//! rebase. The raw JSON is retained at each level so fields this reader does
//! not understand remain available to a future round-trip implementation.

use serde_json::{Map, Value};
use std::{error::Error, fmt};

pub(crate) const DOCUMENT: &str = "herdr-app";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopDocumentError(pub String);

impl fmt::Display for DesktopDocumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for DesktopDocumentError {}

/// Ordered spaces from one machine's Desktop document.
#[derive(Debug, Clone, PartialEq)]
pub struct DesktopDocument {
    pub spaces: Vec<DesktopSpace>,
    /// The entire source value, including top-level fields unknown to this reader.
    pub raw: Value,
}

impl DesktopDocument {
    pub(crate) fn qualify_terminals(&mut self, machine: &str) {
        for tab in self.spaces.iter_mut().flat_map(|space| &mut space.tabs) {
            if let Some(root) = tab.root.as_mut() {
                root.qualify_terminals(machine);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopSpace {
    pub id: String,
    pub name: String,
    pub folder: String,
    pub tabs: Vec<DesktopTab>,
    /// Retains any Desktop fields this version does not interpret.
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DesktopTab {
    pub id: String,
    pub name: String,
    pub root: Option<DesktopNode>,
    /// Retains tab fields such as floating-pane data that this tree view does not interpret.
    pub raw: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    /// Children are side by side; the second child is to the right.
    Row,
    /// Children are stacked; the second child is below the first.
    Column,
}

/// The Desktop pane tree. Opaque nodes are retained rather than discarded.
#[derive(Debug, Clone, PartialEq)]
pub struct DesktopNode {
    /// Desktop pane/container ID, when present.
    pub id: Option<String>,
    pub kind: DesktopNodeKind,
    /// Exact source node, including split sizes and fields not understood here.
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DesktopNodeKind {
    Split {
        direction: SplitDirection,
        children: Vec<DesktopNode>,
        /// Child proportions normalized to sum to 1. Desktop `px` sizes are
        /// represented proportionally here; `raw` keeps their original units.
        weights: Vec<f64>,
    },
    /// A terminal leaf. The value is the core terminal ID referenced by Desktop.
    Terminal { terminal_id: String },
    /// A mod, active-tab context, agent block, or any unrecognized node shape.
    Opaque,
}

impl DesktopNode {
    fn qualify_terminals(&mut self, machine: &str) {
        match &mut self.kind {
            DesktopNodeKind::Terminal { terminal_id } if !terminal_id.contains('/') => {
                *terminal_id = format!("{machine}/{terminal_id}");
            }
            DesktopNodeKind::Split { children, .. } => {
                for child in children {
                    child.qualify_terminals(machine);
                }
            }
            _ => {}
        }
    }

    /// Return terminal references in the same depth-first order as the tree.
    pub fn terminal_ids(&self) -> Vec<&str> {
        let mut result = Vec::new();
        self.collect_terminal_ids(&mut result);
        result
    }

    fn collect_terminal_ids<'a>(&'a self, result: &mut Vec<&'a str>) {
        match &self.kind {
            DesktopNodeKind::Terminal { terminal_id } => result.push(terminal_id),
            DesktopNodeKind::Split { children, .. } => {
                for child in children {
                    child.collect_terminal_ids(result);
                }
            }
            DesktopNodeKind::Opaque => {}
        }
    }
}

/// Read a Desktop `herdr-app` document without changing or normalizing its JSON.
/// Missing optional fields use Desktop's defaults; malformed collection fields
/// are rejected with a path that identifies the problem.
pub fn parse_document(value: Value) -> Result<DesktopDocument, DesktopDocumentError> {
    let object = value.as_object().ok_or_else(|| {
        DesktopDocumentError("Desktop layout document must be a JSON object".into())
    })?;
    let spaces = match object.get("spaces") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(i, value)| parse_space(value, &format!("spaces[{i}]")))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => return Err(DesktopDocumentError("spaces must be an array".into())),
    };
    Ok(DesktopDocument { spaces, raw: value })
}

fn parse_space(value: &Value, path: &str) -> Result<DesktopSpace, DesktopDocumentError> {
    let object = value
        .as_object()
        .ok_or_else(|| DesktopDocumentError(format!("{path} must be an object")))?;
    let tabs = match object.get("tabs") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .enumerate()
            .map(|(i, value)| parse_tab(value, &format!("{path}.tabs[{i}]")))
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(DesktopDocumentError(format!(
                "{path}.tabs must be an array"
            )));
        }
    };
    Ok(DesktopSpace {
        id: string_or_empty(object, "id"),
        name: string_or_empty(object, "name"),
        folder: string_or_empty(object, "folder"),
        tabs,
        raw: value.clone(),
    })
}

fn parse_tab(value: &Value, path: &str) -> Result<DesktopTab, DesktopDocumentError> {
    let object = value
        .as_object()
        .ok_or_else(|| DesktopDocumentError(format!("{path} must be an object")))?;
    let root = match object.get("root") {
        None | Some(Value::Null) => None,
        Some(root) => Some(parse_node(root, &format!("{path}.root"))?),
    };
    Ok(DesktopTab {
        id: string_or_empty(object, "id"),
        name: string_or_empty(object, "name"),
        root,
        raw: value.clone(),
    })
}

fn parse_node(value: &Value, path: &str) -> Result<DesktopNode, DesktopDocumentError> {
    let Some(object) = value.as_object() else {
        // Keep malformed/future node variants opaque rather than losing them.
        return Ok(DesktopNode {
            id: None,
            kind: DesktopNodeKind::Opaque,
            raw: value.clone(),
        });
    };
    let id = object.get("id").and_then(Value::as_str).map(str::to_owned);
    let kind = match object.get("type").and_then(Value::as_str) {
        Some("row") | Some("column") => {
            let direction = if object.get("type").and_then(Value::as_str) == Some("row") {
                SplitDirection::Row
            } else {
                SplitDirection::Column
            };
            let children = match object.get("children") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .enumerate()
                    .map(|(i, child)| parse_node(child, &format!("{path}.children[{i}]")))
                    .collect::<Result<Vec<_>, _>>()?,
                Some(_) => {
                    return Err(DesktopDocumentError(format!(
                        "{path}.children must be an array"
                    )));
                }
            };
            let weights = normalized_child_weights(&children);
            DesktopNodeKind::Split {
                direction,
                children,
                weights,
            }
        }
        Some("block") => match object.get("content").and_then(Value::as_object) {
            Some(content) => match content.get("terminal").and_then(Value::as_str) {
                Some(terminal_id) => DesktopNodeKind::Terminal {
                    terminal_id: terminal_id.to_owned(),
                },
                None => DesktopNodeKind::Opaque,
            },
            None => DesktopNodeKind::Opaque,
        },
        _ => DesktopNodeKind::Opaque,
    };
    Ok(DesktopNode {
        id,
        kind,
        raw: value.clone(),
    })
}

fn normalized_child_weights(children: &[DesktopNode]) -> Vec<f64> {
    if children.is_empty() {
        return Vec::new();
    }
    let values: Vec<f64> = children
        .iter()
        .map(|child| {
            let size = child.raw.get("size").and_then(Value::as_object);
            size.and_then(|size| size.get("weight").or_else(|| size.get("px")))
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0)
                .unwrap_or(1.0)
        })
        .collect();
    let max = values.iter().copied().fold(0.0_f64, f64::max);
    if max == 0.0 || !max.is_finite() {
        return vec![1.0 / children.len() as f64; children.len()];
    }
    let scaled: Vec<f64> = values.iter().map(|value| value / max).collect();
    let total: f64 = scaled.iter().sum();
    if total == 0.0 || !total.is_finite() {
        return vec![1.0 / children.len() as f64; children.len()];
    }
    scaled.into_iter().map(|weight| weight / total).collect()
}

fn string_or_empty(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Desktop identifies a terminal's workspace membership with these labels.
/// The IDs are local to the core, so do not strip/add a machine prefix here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopMembership {
    pub space_id: String,
    pub tab_id: String,
}

pub(crate) fn space_id_from_labels(labels: &Map<String, Value>) -> Option<&str> {
    labels.get("herdr.space")?.as_str()
}

/// Extract membership for a terminal from its core labels, if both labels exist.
pub fn membership_from_labels(labels: &Map<String, Value>) -> Option<DesktopMembership> {
    let space_id = space_id_from_labels(labels)?.to_owned();
    let tab_id = labels.get("herdr.tab")?.as_str()?.to_owned();
    Some(DesktopMembership { space_id, tab_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_desktop_spaces_tabs_and_terminal_leaves_in_order() {
        let value = json!({
            "spaces": [{
                "id": "space-a", "name": "work", "folder": "/repo",
                "tabs": [{
                    "id": "tab-a", "name": "review",
                    "root": {"id":"tab-a", "type":"row", "children":[
                        {"id":"pane-a", "type":"block", "content":{"terminal":"t1"}},
                        {"id":"pane-b", "type":"block", "content":{"terminal":"t2"}}
                    ]}
                }]
            }]
        });
        let doc = parse_document(value).unwrap();
        assert_eq!(doc.spaces[0].id, "space-a");
        assert_eq!(doc.spaces[0].name, "work");
        assert_eq!(doc.spaces[0].folder, "/repo");
        assert_eq!(doc.spaces[0].tabs[0].id, "tab-a");
        assert_eq!(doc.spaces[0].tabs[0].name, "review");
        let root = doc.spaces[0].tabs[0].root.as_ref().unwrap();
        assert_eq!(root.terminal_ids(), vec!["t1", "t2"]);
        assert_eq!(root.raw["children"][0]["id"], "pane-a");
    }

    #[test]
    fn remote_terminal_addresses_are_qualified_only_in_the_projection() {
        let raw = json!({"spaces":[{"tabs":[{"root":{
            "type":"row", "children":[
                {"type":"block", "content":{"terminal":"t1"}},
                {"type":"block", "content":{"terminal":"other/t1"}}
            ]
        }}]}]});
        let mut doc = parse_document(raw.clone()).unwrap();
        doc.qualify_terminals("workbox");
        let root = doc.spaces[0].tabs[0].root.as_ref().unwrap();
        assert_eq!(root.terminal_ids(), vec!["workbox/t1", "other/t1"]);
        assert_eq!(doc.raw, raw);
    }

    #[test]
    fn parses_nested_nary_splits_and_normalizes_child_sizes() {
        let doc = parse_document(json!({"spaces":[{"tabs":[{"root":{
            "id":"root", "type":"row", "children":[
                {"id":"a", "type":"block", "size":{"weight":2}, "content":{"terminal":"ta"}},
                {"id":"nested", "type":"column", "size":{"weight":1}, "children":[
                    {"id":"b", "type":"block", "size":{"px":240}, "content":{"terminal":"tb"}},
                    {"id":"c", "type":"block", "size":{"px":120}, "content":{"terminal":"tc"}}
                ]},
                {"id":"d", "type":"block", "size":{"weight":1}, "content":{"terminal":"td"}}
            ]
        }}]}]}))
        .unwrap();
        let root = doc.spaces[0].tabs[0].root.as_ref().unwrap();
        let DesktopNodeKind::Split {
            direction,
            children,
            weights,
        } = &root.kind
        else {
            panic!("expected row")
        };
        assert_eq!(*direction, SplitDirection::Row);
        assert_eq!(children.len(), 3);
        assert_eq!(weights.as_slice(), &[0.5, 0.25, 0.25]);
        let DesktopNodeKind::Split {
            direction,
            children,
            weights,
        } = &children[1].kind
        else {
            panic!("expected nested column")
        };
        assert_eq!(*direction, SplitDirection::Column);
        assert_eq!(children.len(), 2);
        assert_eq!(weights.as_slice(), &[2.0 / 3.0, 1.0 / 3.0]);
    }

    #[test]
    fn keeps_unknown_blocks_opaque_and_preserves_their_source_json() {
        let value = json!({"spaces":[{"id":"s", "tabs":[{"id":"t", "root":{
            "id":"root", "type":"column", "children":[
                {"id":"terminal-pane", "type":"block", "content":{"terminal":"t1"}},
                {"id":"viewer", "type":"block", "content":{"mod":"files", "props":{"path":"/repo"}}, "future":true},
                {"id":"agent", "type":"block", "content":{"agent":"focused"}}
            ]
        }, "future_tab_field":{"x":1}}]}], "future_document_field":[1,2]});
        let doc = parse_document(value.clone()).unwrap();
        let root = doc.spaces[0].tabs[0].root.as_ref().unwrap();
        let DesktopNodeKind::Split { children, .. } = &root.kind else {
            panic!("expected split")
        };
        assert!(matches!(children[1].kind, DesktopNodeKind::Opaque));
        assert!(matches!(children[2].kind, DesktopNodeKind::Opaque));
        assert_eq!(
            children[1].raw,
            value["spaces"][0]["tabs"][0]["root"]["children"][1]
        );
        assert_eq!(doc.raw, value);
        assert_eq!(doc.spaces[0].tabs[0].raw["future_tab_field"]["x"], 1);
    }

    #[test]
    fn desktop_labels_supply_membership_without_machine_prefix_changes() {
        let labels = json!({"herdr.space":"space-id", "herdr.tab":"tab-id"});
        assert_eq!(
            membership_from_labels(labels.as_object().unwrap()),
            Some(DesktopMembership {
                space_id: "space-id".into(),
                tab_id: "tab-id".into()
            })
        );
        assert!(membership_from_labels(&Map::new()).is_none());
    }

    #[test]
    fn malformed_collection_shapes_return_a_pathful_error() {
        let error = parse_document(json!({"spaces":[{"tabs":false}]})).unwrap_err();
        assert!(error.to_string().contains("spaces[0].tabs"));
    }
}
