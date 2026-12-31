//! Publish newly created Core terminals into the Desktop layout document.
//!
//! The document is a whole-value compare-and-swap. This module edits only the
//! requested space/tab/root paths and keeps every other JSON field intact.

use ratatui::layout::Direction;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::io;

use super::{connection, desktop, CoreTerminalRef};

use super::desktop::DOCUMENT;
const MAX_ATTEMPTS: usize = 3;

pub(crate) struct Placement {
    pub terminal: CoreTerminalRef,
    pub space_id: String,
    pub space_name: String,
    pub folder: String,
    pub tab_id: String,
    pub tab_name: String,
    pub anchor: Option<Anchor>,
}

pub(crate) struct Anchor {
    pub terminal: String,
    pub direction: Direction,
    /// Fraction allocated to the newly published terminal.
    pub ratio: f32,
    pub before: bool,
}

pub(crate) fn publish(placements: Vec<Placement>) -> io::Result<()> {
    let mut by_machine = BTreeMap::<_, Vec<_>>::new();
    for placement in &placements {
        by_machine
            .entry(placement.terminal.machine_and_id().0)
            .or_default()
            .push(placement);
    }
    let mut result = Ok(());
    for (machine, placements) in by_machine {
        if let Err(error) = publish_for_machine(machine, &placements) {
            result = Err(error);
        }
    }
    result
}

fn document_params(machine: Option<&str>) -> Value {
    let mut params = json!({"name": DOCUMENT});
    if let Some(machine) = machine {
        params["on"] = json!(machine);
    }
    params
}

fn publish_for_machine(machine: Option<&str>, placements: &[&Placement]) -> io::Result<()> {
    let params = document_params(machine);
    let mut previous_doc: Option<Value> = None;
    let mut removed_targets = HashSet::new();
    for attempt in 0..MAX_ATTEMPTS {
        let terminals = live_terminals()?;
        let doc = connection::call("doc.get", params.clone())?;
        let version = doc["version"]
            .as_u64()
            .ok_or_else(|| invalid("Desktop document has no version"))?;
        let value = if doc.get("value").is_none_or(Value::is_null) {
            json!({"spaces": []})
        } else {
            doc["value"].clone()
        };
        // Parsing validates known collection shapes before any write, while raw
        // JSON patching below retains all fields this client does not know.
        desktop::parse_document(value.clone())
            .map_err(|e| invalid(format!("invalid Desktop document: {e}")))?;

        if let Some(previous) = &previous_doc {
            for placement in placements {
                let key = (placement.space_id.clone(), placement.tab_id.clone());
                if has_target(previous, &key.0, &key.1) && !has_target(&value, &key.0, &key.1) {
                    removed_targets.insert(key);
                }
            }
        }
        previous_doc = Some(value.clone());

        let mut next = value.clone();
        let mut changed = false;
        for placement in placements {
            if !is_live(&terminals, &placement.terminal)
                || contains_terminal(&next, placement.terminal.machine_and_id().1)
            {
                continue;
            }
            let anchor_location = placement
                .anchor
                .as_ref()
                .and_then(|anchor| find_terminal_location(&next, &anchor.terminal));
            let (space_id, tab_id) = anchor_location
                .as_ref()
                .map(|(space, tab)| (space.as_str(), tab.as_str()))
                .unwrap_or((&placement.space_id, &placement.tab_id));
            if removed_targets.contains(&(space_id.to_owned(), tab_id.to_owned())) {
                continue;
            }
            if patch_placement(&mut next, placement, space_id, tab_id)? {
                changed = true;
            }
        }

        if changed {
            let mut update = params.clone();
            update["version"] = json!(version);
            update["value"] = next.clone();
            match connection::call("doc.set", update) {
                Ok(_) => {}
                Err(error) if is_conflict(&error) && attempt + 1 < MAX_ATTEMPTS => continue,
                Err(error) => return Err(error),
            }
        }

        // Reconcile labels from the document's actual final placement. This
        // also repairs a prior successful document write whose label call failed.
        for placement in placements {
            if !is_live(&terminals, &placement.terminal) {
                continue;
            }
            let Some((space_id, tab_id)) =
                find_terminal_location(&next, placement.terminal.machine_and_id().1)
            else {
                continue;
            };
            ensure_terminal_labels(&placement.terminal, &space_id, &tab_id)?;
        }
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "Desktop document kept changing during publish",
    ))
}

/// A missing terminal can be a disconnected machine. Only a positive
/// finished record for the same terminal incarnation permits a layout edit.
pub(crate) fn remove_finished(candidates: &HashSet<CoreTerminalRef>) -> HashSet<CoreTerminalRef> {
    let mut retry = HashSet::new();
    let mut by_machine = BTreeMap::<_, Vec<_>>::new();
    for reference in candidates {
        let (machine, id) = reference.machine_and_id();
        let result = connection::call_with_timeout(
            "terminal.get",
            json!({"terminal":reference.address}),
            std::time::Duration::from_secs(2),
        );
        match result {
            Ok(record)
                if record["state"] == "finished"
                    && record["created_ms"].as_u64() == Some(reference.created_ms)
                    && record["address"] == reference.address =>
            {
                by_machine.entry(machine).or_default().push((id, reference));
            }
            Ok(_) => {}
            Err(err) if err.to_string().contains("not_found") => {}
            Err(err) => {
                tracing::debug!(%err, "could not confirm Core terminal exit");
                retry.insert(reference.clone());
            }
        }
    }
    for (machine, terminals) in by_machine {
        let ids = terminals.iter().map(|(id, _)| *id).collect();
        if let Err(err) = prune_document(machine, &ids) {
            tracing::warn!(%err, ?machine, "could not remove finished panes from Desktop");
            retry.extend(
                terminals
                    .into_iter()
                    .map(|(_, reference)| reference.clone()),
            );
        }
    }
    retry
}

fn prune_document(machine: Option<&str>, ids: &HashSet<&str>) -> io::Result<()> {
    edit_document(machine, |doc| Ok(prune_finished(doc, ids)))
}

fn prune_finished(doc: &mut Value, ids: &HashSet<&str>) -> bool {
    let Some(spaces) = doc["spaces"].as_array_mut() else {
        return false;
    };
    let mut changed = false;
    spaces.retain_mut(|space| {
        let Some(tabs) = space["tabs"].as_array_mut() else {
            return true;
        };
        let count = tabs.len();
        tabs.retain_mut(|tab| {
            let mut removed = tab
                .get_mut("root")
                .is_some_and(|root| prune_node(root, ids));
            if let Some(floating) = tab.get_mut("floating").and_then(Value::as_array_mut) {
                floating.retain_mut(|item| {
                    let pane = if item.get("pane").is_some() {
                        &mut item["pane"]
                    } else {
                        item
                    };
                    if prune_node(pane, ids) {
                        removed = true;
                        return !pane.is_null();
                    }
                    true
                });
            }
            changed |= removed;
            !removed
                || !tab["root"].is_null()
                || tab
                    .get("floating")
                    .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
        });
        !tabs.is_empty() || count == 0
    });
    changed
}

fn prune_node(node: &mut Value, ids: &HashSet<&str>) -> bool {
    match node.get("type").and_then(Value::as_str) {
        Some("block")
            if node
                .pointer("/content/terminal")
                .and_then(Value::as_str)
                .is_some_and(|id| ids.contains(id)) =>
        {
            *node = Value::Null;
            true
        }
        Some("row" | "column") => {
            let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) else {
                return false;
            };
            let mut changed = false;
            children.retain_mut(|child| {
                let removed = prune_node(child, ids);
                changed |= removed;
                !removed || !child.is_null()
            });
            if changed && children.is_empty() {
                *node = Value::Null;
            } else if changed && children.len() == 1 {
                let mut child = children.remove(0);
                if let Some(size) = node.get("size") {
                    child = with_size(child, size.clone());
                } else if let Some(object) = child.as_object_mut() {
                    object.remove("size");
                }
                *node = child;
            }
            changed
        }
        _ => false,
    }
}

/// Rename an existing Desktop space without replacing any of its other fields.
/// A space removed before the current document read is a safe no-op.
pub(crate) fn rename_space(machine: Option<&str>, space_id: &str, name: &str) -> io::Result<()> {
    edit_document(machine, |doc| patch_space_name(doc, space_id, name))
}

pub(crate) fn rename_tab(
    machine: Option<&str>,
    space_id: &str,
    tab_id: &str,
    name: &str,
) -> io::Result<()> {
    edit_document(machine, |doc| patch_tab_name(doc, space_id, tab_id, name))
}

fn patch_tab_name(doc: &mut Value, space_id: &str, tab_id: &str, name: &str) -> io::Result<bool> {
    let Some(spaces) = doc.get_mut("spaces").and_then(Value::as_array_mut) else {
        return Ok(false);
    };
    let mut matches = spaces
        .iter_mut()
        .filter(|space| space["id"] == space_id)
        .filter_map(|space| space.get_mut("tabs").and_then(Value::as_array_mut))
        .flatten()
        .filter(|tab| tab["id"] == tab_id);
    let Some(tab) = matches.next() else {
        return Ok(false);
    };
    if matches.next().is_some() {
        return Err(invalid("Desktop document has duplicate tab ids"));
    }
    if tab["name"] == name {
        return Ok(false);
    }
    tab["name"] = json!(name);
    Ok(true)
}

fn edit_document(
    machine: Option<&str>,
    edit: impl Fn(&mut Value) -> io::Result<bool>,
) -> io::Result<()> {
    let params = document_params(machine);
    for attempt in 0..MAX_ATTEMPTS {
        let doc = connection::call("doc.get", params.clone())?;
        let Some(value) = doc.get("value").filter(|value| !value.is_null()) else {
            return Ok(());
        };
        let version = doc["version"]
            .as_u64()
            .ok_or_else(|| invalid("Desktop document has no version"))?;
        let mut next = value.clone();
        desktop::parse_document(next.clone())
            .map_err(|e| invalid(format!("invalid Desktop document: {e}")))?;
        if !edit(&mut next)? {
            return Ok(());
        }
        let mut update = params.clone();
        update["version"] = json!(version);
        update["value"] = next;
        match connection::call("doc.set", update) {
            Ok(_) => return Ok(()),
            Err(error) if is_conflict(&error) && attempt + 1 < MAX_ATTEMPTS => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "Desktop document kept changing during edit",
    ))
}

fn live_terminals() -> io::Result<Vec<CoreTerminalRef>> {
    let value = connection::call("terminal.list", json!({}))?;
    let rows = value
        .get("terminals")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("terminal.list returned no terminal array"))?;
    rows.iter()
        .map(|row| {
            serde_json::from_value::<CoreTerminalRef>(row.clone())
                .map_err(|e| invalid(format!("terminal.list returned a malformed reference: {e}")))
        })
        .collect()
}

fn is_live(terminals: &[CoreTerminalRef], reference: &CoreTerminalRef) -> bool {
    terminals.iter().any(|terminal| terminal == reference)
}

fn ensure_terminal_labels(
    reference: &CoreTerminalRef,
    space_id: &str,
    tab_id: &str,
) -> io::Result<()> {
    let value = connection::call("terminal.get", json!({"terminal": reference.address}))?;
    let live: CoreTerminalRef = serde_json::from_value(value.clone())
        .map_err(|e| invalid(format!("terminal.get returned a malformed reference: {e}")))?;
    if live != *reference {
        return Ok(());
    }
    let labels = value.get("labels").and_then(Value::as_object);
    let space_label = labels.and_then(|labels| labels.get("herdr.space"));
    let tab_label = labels.and_then(|labels| labels.get("herdr.tab"));
    let existing_space = space_label.and_then(Value::as_str);
    let existing_tab = tab_label.and_then(Value::as_str);
    if (space_label.is_some() && existing_space.is_none())
        || (tab_label.is_some() && existing_tab.is_none())
    {
        return Ok(());
    }
    if existing_space.is_some_and(|value| value != space_id)
        || existing_tab.is_some_and(|value| value != tab_id)
    {
        return Ok(());
    }
    if existing_space == Some(space_id) && existing_tab == Some(tab_id) {
        return Ok(());
    }
    connection::call(
        "terminal.label",
        json!({
            "terminal": reference.address,
            "labels": {"herdr.space": space_id, "herdr.tab": tab_id}
        }),
    )
    .map(|_| ())
}

fn is_conflict(error: &io::Error) -> bool {
    error.to_string().to_ascii_lowercase().contains("conflict")
}

fn patch_placement(
    doc: &mut Value,
    placement: &Placement,
    space_id: &str,
    tab_id: &str,
) -> io::Result<bool> {
    if contains_terminal(doc, placement.terminal.machine_and_id().1) {
        return Ok(false);
    }
    if let Some(anchor) = &placement.anchor {
        if !anchor.ratio.is_finite() || anchor.ratio <= 0.0 || anchor.ratio >= 1.0 {
            return Err(invalid(
                "anchor ratio must be a finite fraction between 0 and 1",
            ));
        }
    }
    let mut ids = Vec::new();
    collect_ids(doc, &mut ids);
    let object = doc
        .as_object_mut()
        .ok_or_else(|| invalid("Desktop document must be an object"))?;
    let spaces = ensure_array(object, "spaces")?;
    if spaces
        .iter()
        .any(|space| space.get("id").and_then(Value::as_str).is_none())
    {
        return Err(invalid("every Desktop space must have a string id"));
    }
    let space = match spaces
        .iter_mut()
        .find(|space| space.get("id").and_then(Value::as_str) == Some(space_id))
    {
        Some(space) => space,
        None => {
            spaces.push(json!({"id":space_id,"name":placement.space_name,"folder":placement.folder,"tabs":[]}));
            spaces
                .last_mut()
                .ok_or_else(|| invalid("failed to add Desktop space"))?
        }
    };
    let space_obj = space
        .as_object_mut()
        .ok_or_else(|| invalid("target Desktop space must be an object"))?;
    let tabs = ensure_array(space_obj, "tabs")?;
    if tabs
        .iter()
        .any(|tab| tab.get("id").and_then(Value::as_str).is_none())
    {
        return Err(invalid(
            "every tab in the target Desktop space must have a string id",
        ));
    }
    let tab = match tabs
        .iter_mut()
        .find(|tab| tab.get("id").and_then(Value::as_str) == Some(tab_id))
    {
        Some(tab) => tab,
        None => {
            tabs.push(json!({"id":tab_id,"name":placement.tab_name,"root":null}));
            tabs.last_mut()
                .ok_or_else(|| invalid("failed to add Desktop tab"))?
        }
    };
    let tab_obj = tab
        .as_object_mut()
        .ok_or_else(|| invalid("target Desktop tab must be an object"))?;
    let root = tab_obj.entry("root").or_insert(Value::Null);
    if root.is_null() {
        *root = terminal_leaf(&placement.terminal, &mut ids);
        return Ok(true);
    }
    let Some(anchor) = &placement.anchor else {
        return insert_beside_root(root, &placement.terminal, &mut ids);
    };
    if !insert_at_anchor(root, anchor, &placement.terminal, &mut ids)? {
        return insert_beside_root(root, &placement.terminal, &mut ids);
    }
    Ok(true)
}

fn patch_space_name(doc: &mut Value, space_id: &str, name: &str) -> io::Result<bool> {
    let object = doc
        .as_object_mut()
        .ok_or_else(|| invalid("Desktop document must be an object"))?;
    let Some(spaces) = object.get_mut("spaces") else {
        return Ok(false);
    };
    let Some(spaces) = spaces.as_array_mut() else {
        if spaces.is_null() {
            return Ok(false);
        }
        return Err(invalid("spaces must be an array"));
    };
    if spaces
        .iter()
        .any(|space| space.get("id").and_then(Value::as_str).is_none())
    {
        return Err(invalid("every Desktop space must have a string id"));
    }
    let mut matching = spaces
        .iter()
        .enumerate()
        .filter(|(_, space)| space.get("id").and_then(Value::as_str) == Some(space_id));
    let Some(index) = matching.next().map(|(index, _)| index) else {
        return Ok(false);
    };
    if matching.next().is_some() {
        return Err(invalid("Desktop document has duplicate space ids"));
    }
    let space = spaces
        .get_mut(index)
        .ok_or_else(|| invalid("target Desktop space disappeared"))?;
    let space = space
        .as_object_mut()
        .ok_or_else(|| invalid("target Desktop space must be an object"))?;
    if space.get("name").and_then(Value::as_str) == Some(name) {
        return Ok(false);
    }
    space.insert("name".into(), Value::String(name.to_owned()));
    Ok(true)
}

fn ensure_array<'a>(
    object: &'a mut Map<String, Value>,
    key: &str,
) -> io::Result<&'a mut Vec<Value>> {
    if !object.contains_key(key) || object[key].is_null() {
        object.insert(key.to_owned(), Value::Array(Vec::new()));
    }
    object
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid(format!("{key} must be an array")))
}

fn insert_beside_root(
    root: &mut Value,
    terminal: &CoreTerminalRef,
    ids: &mut Vec<String>,
) -> io::Result<bool> {
    let old = root.take();
    let id = unique_id(terminal, "split", ids);
    let leaf = terminal_leaf(terminal, ids);
    *root = json!({"id":id,"type":"row","children":[
        with_size(old, json!({"weight":1})), with_size(leaf, json!({"weight":1}))
    ]});
    Ok(true)
}

fn insert_at_anchor(
    root: &mut Value,
    anchor: &Anchor,
    terminal: &CoreTerminalRef,
    ids: &mut Vec<String>,
) -> io::Result<bool> {
    let Some(children) = root.get_mut("children").and_then(Value::as_array_mut) else {
        if root.pointer("/content/terminal").and_then(Value::as_str) == Some(&anchor.terminal) {
            wrap_node(root, anchor, terminal, ids);
            return Ok(true);
        }
        return Ok(false);
    };
    for child in children {
        if child.pointer("/content/terminal").and_then(Value::as_str) == Some(&anchor.terminal) {
            wrap_node(child, anchor, terminal, ids);
            return Ok(true);
        }
        if child.get("children").is_some() && insert_at_anchor(child, anchor, terminal, ids)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn wrap_node(node: &mut Value, anchor: &Anchor, terminal: &CoreTerminalRef, ids: &mut Vec<String>) {
    let old = node.take();
    let id = unique_id(terminal, "split", ids);
    let ratio = anchor.ratio as f64;
    let existing = with_size(old, json!({"weight":1.0 - ratio}));
    let new = with_size(terminal_leaf(terminal, ids), json!({"weight":ratio}));
    let direction = match anchor.direction {
        Direction::Horizontal => "row",
        Direction::Vertical => "column",
    };
    let children = if anchor.before {
        vec![new, existing]
    } else {
        vec![existing, new]
    };
    *node = json!({"id":id,"type":direction,"children":children});
}

fn with_size(mut node: Value, size: Value) -> Value {
    if let Some(object) = node.as_object_mut() {
        object.insert("size".into(), size);
    }
    node
}

fn terminal_leaf(terminal: &CoreTerminalRef, ids: &mut Vec<String>) -> Value {
    json!({"id":unique_id(terminal,"pane",ids),"type":"block","content":{"terminal":terminal.machine_and_id().1}})
}

fn unique_id(terminal: &CoreTerminalRef, kind: &str, ids: &mut Vec<String>) -> String {
    let base = format!(
        "herdr-{kind}-{}-{}",
        terminal.created_ms,
        terminal
            .address
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
    );
    if !ids.iter().any(|id| id == &base) {
        ids.push(base.clone());
        return base;
    }
    for suffix in 2.. {
        let candidate = format!("{base}-{suffix}");
        if !ids.iter().any(|id| id == &candidate) {
            ids.push(candidate.clone());
            return candidate;
        }
    }
    unreachable!("unbounded ID suffix search")
}

fn collect_ids(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            if let Some(id) = object.get("id").and_then(Value::as_str) {
                ids.push(id.to_owned());
            }
            for value in object.values() {
                collect_ids(value, ids);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_ids(value, ids);
            }
        }
        _ => {}
    }
}

fn contains_terminal(value: &Value, terminal: &str) -> bool {
    match value {
        Value::Object(object) => {
            object.get("terminal").and_then(Value::as_str) == Some(terminal)
                || object
                    .values()
                    .any(|value| contains_terminal(value, terminal))
        }
        Value::Array(values) => values
            .iter()
            .any(|value| contains_terminal(value, terminal)),
        _ => false,
    }
}

fn has_target(doc: &Value, space_id: &str, tab_id: &str) -> bool {
    doc.get("spaces")
        .and_then(Value::as_array)
        .is_some_and(|spaces| {
            spaces.iter().any(|space| {
                space.get("id").and_then(Value::as_str) == Some(space_id)
                    && space
                        .get("tabs")
                        .and_then(Value::as_array)
                        .is_some_and(|tabs| {
                            tabs.iter()
                                .any(|tab| tab.get("id").and_then(Value::as_str) == Some(tab_id))
                        })
            })
        })
}

/// Resolve only recognized terminal blocks in a tab's root and floating panes.
/// Opaque Desktop extensions are deliberately not interpreted as placements.
fn find_terminal_location(doc: &Value, terminal: &str) -> Option<(String, String)> {
    let spaces = doc.get("spaces")?.as_array()?;
    for space in spaces {
        let space_id = space.get("id")?.as_str()?;
        let tabs = space.get("tabs")?.as_array()?;
        for tab in tabs {
            let tab_id = tab.get("id")?.as_str()?;
            if recognized_node_contains(tab.get("root")?, terminal)
                || tab
                    .get("floating")
                    .and_then(Value::as_array)
                    .is_some_and(|floating| {
                        floating.iter().any(|item| {
                            item.get("pane")
                                .is_some_and(|pane| recognized_node_contains(pane, terminal))
                                || recognized_node_contains(item, terminal)
                        })
                    })
            {
                return Some((space_id.to_owned(), tab_id.to_owned()));
            }
        }
    }
    None
}

fn recognized_node_contains(node: &Value, terminal: &str) -> bool {
    match node.get("type").and_then(Value::as_str) {
        Some("block") => {
            node.pointer("/content/terminal").and_then(Value::as_str) == Some(terminal)
        }
        Some("row") | Some("column") => {
            node.get("children")
                .and_then(Value::as_array)
                .is_some_and(|children| {
                    children
                        .iter()
                        .any(|child| recognized_node_contains(child, terminal))
                })
        }
        _ => false,
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement(address: &str) -> Placement {
        Placement {
            terminal: CoreTerminalRef {
                address: address.into(),
                created_ms: 3,
            },
            space_id: "s".into(),
            space_name: "Space".into(),
            folder: "/work".into(),
            tab_id: "t".into(),
            tab_name: "Tab".into(),
            anchor: None,
        }
    }

    fn apply(doc: &mut Value, placement: &Placement) -> io::Result<bool> {
        patch_placement(doc, placement, &placement.space_id, &placement.tab_id)
    }

    #[test]
    fn exit_removes_only_the_finished_pane_and_its_empty_ancestors() {
        let mut doc = json!({"spaces":[
            {"id":"gone","tabs":[{"root":{"type":"block","content":{"terminal":"t1"}}}]},
            {"id":"kept","tabs":[
                {"id":"empty","root":{"type":"block","content":{"terminal":"t2"}}},
                {"id":"split","root":{"type":"row","children":[
                    {"type":"block","content":{"terminal":"t1"}},
                    {"type":"block","content":{"terminal":"t3"},"size":{"weight":0.5}}
                ]}},
                {"id":"floating","root":{"type":"block","content":{"terminal":"t1"}},
                 "floating":[{"pane":{"type":"block","content":{"terminal":"t2"}}},
                             {"pane":{"type":"block","content":{"mod":"notes"}}}]},
                {"id":"opaque","root":{"type":"mod","content":{"terminal":"t1"}}}
            ]}
        ]});
        let ids = HashSet::from(["t1", "t2"]);
        assert!(prune_finished(&mut doc, &ids));
        assert_eq!(doc["spaces"].as_array().unwrap().len(), 1);
        let tabs = doc["spaces"][0]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 3);
        assert_eq!(
            tabs[0]["root"],
            json!({"type":"block","content":{"terminal":"t3"}})
        );
        assert_eq!(tabs[1]["floating"].as_array().unwrap().len(), 1);
        assert_eq!(tabs[1]["floating"][0]["pane"]["content"]["mod"], "notes");
        assert_eq!(tabs[2]["root"]["type"], "mod");
        assert!(!prune_finished(&mut doc, &ids));
    }

    #[test]
    fn rename_space_changes_only_the_matching_name_and_is_idempotent() {
        let mut doc = json!({"future":{"keep":true},"spaces":[
            {"id":"s","name":"Old","folder":"/work","future_space":7,"tabs":[{"id":"t","root":null,"future_tab":9}]},
            {"id":"other","name":"Other","tabs":[]}
        ]});
        assert!(patch_space_name(&mut doc, "s", "New").unwrap());
        assert_eq!(doc["spaces"][0]["name"], "New");
        assert_eq!(doc["spaces"][0]["folder"], "/work");
        assert_eq!(doc["spaces"][0]["future_space"], 7);
        assert_eq!(doc["spaces"][0]["tabs"][0]["future_tab"], 9);
        assert_eq!(doc["spaces"][1]["name"], "Other");
        assert_eq!(doc["future"]["keep"], true);
        assert!(!patch_space_name(&mut doc, "s", "New").unwrap());
    }

    #[test]
    fn rename_space_does_not_recreate_a_removed_space() {
        let mut doc = json!({"spaces":[]});
        assert!(!patch_space_name(&mut doc, "removed", "Name").unwrap());
        assert_eq!(doc, json!({"spaces":[]}));
    }

    #[test]
    fn rename_space_rejects_malformed_space_ids() {
        let mut doc = json!({"spaces":[{"name":"No id"}]});
        let error = patch_space_name(&mut doc, "s", "Name").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn patch_is_idempotent_and_preserves_unrelated_fields() {
        let mut doc = json!({"future":{"keep":true},"spaces":[{"id":"s","name":"Space","folder":"/work","future_space":7,"tabs":[{"id":"t","name":"Tab","root":{"id":"old","type":"block","content":{"terminal":"old"}},"floating":[{"x":1}],"future_tab":9}]}]});
        assert!(apply(&mut doc, &placement("new")).unwrap());
        assert!(contains_terminal(&doc, "new"));
        assert_eq!(doc["future"]["keep"], true);
        assert_eq!(doc["spaces"][0]["future_space"], 7);
        assert_eq!(doc["spaces"][0]["tabs"][0]["floating"][0]["x"], 1);
        assert_eq!(doc["spaces"][0]["tabs"][0]["future_tab"], 9);
        assert!(contains_terminal(&doc, "old"));
        assert!(!apply(&mut doc, &placement("new")).unwrap());
    }

    #[test]
    fn remote_placement_writes_the_machine_local_terminal_id() {
        let mut doc = json!({"spaces":[]});
        let remote = placement("workbox/t1");
        assert!(apply(&mut doc, &remote).unwrap());
        assert!(contains_terminal(&doc, "t1"));
        assert!(!contains_terminal(&doc, "workbox/t1"));
        assert!(!apply(&mut doc, &remote).unwrap());
    }

    #[test]
    fn anchored_patch_wraps_only_target_and_keeps_sibling_raw_data() {
        let mut p = placement("new");
        p.anchor = Some(Anchor {
            terminal: "anchor".into(),
            direction: Direction::Horizontal,
            ratio: 0.25,
            before: true,
        });
        let mut doc = json!({"spaces":[{"id":"s","tabs":[{"id":"t","root":{"id":"root","type":"row","children":[{"id":"anchor-pane","type":"block","content":{"terminal":"anchor"},"size":{"px":420},"opaque":true},{"id":"sibling","type":"block","content":{"terminal":"other"},"size":{"weight":2}}]}}]}]});
        apply(&mut doc, &p).unwrap();
        let root = &doc["spaces"][0]["tabs"][0]["root"];
        assert_eq!(root["children"][1]["id"], "sibling");
        assert_eq!(root["children"][0]["children"][0]["id"], "herdr-pane-3-new");
        assert_eq!(root["children"][0]["children"][1]["opaque"], true);
        assert_eq!(root["children"][0]["children"][1]["size"]["weight"], 0.75);
    }

    #[test]
    fn concurrent_unrelated_fields_survive_rebased_patch() {
        let mut fresh = json!({"spaces":[],"concurrent":{"value":42}});
        apply(&mut fresh, &placement("new")).unwrap();
        assert_eq!(fresh["concurrent"]["value"], 42);
        assert_eq!(
            fresh["spaces"][0]["tabs"][0]["root"]["content"]["terminal"],
            "new"
        );
    }

    #[test]
    fn resolves_floating_terminal_membership() {
        let doc = json!({"spaces":[{"id":"space","tabs":[{"id":"tab","root":null,"floating":[
            {"pane":{"id":"float","type":"block","content":{"terminal":"term"}},"rect":[0.1,0.1,0.5,0.5]}
        ]}]}]});
        assert_eq!(
            find_terminal_location(&doc, "term"),
            Some(("space".into(), "tab".into()))
        );
    }

    #[test]
    fn missing_anchor_falls_back_beside_tab_root() {
        let mut p = placement("new");
        p.anchor = Some(Anchor {
            terminal: "moved-away".into(),
            direction: Direction::Vertical,
            ratio: 0.4,
            before: false,
        });
        let mut doc = json!({"spaces":[{"id":"s","tabs":[{"id":"t","root":{"id":"old","type":"block","content":{"terminal":"root-terminal"}}}]}]});
        apply(&mut doc, &p).unwrap();
        assert_eq!(
            doc["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]["terminal"],
            "root-terminal"
        );
        assert_eq!(
            doc["spaces"][0]["tabs"][0]["root"]["children"][1]["content"]["terminal"],
            "new"
        );
    }
}
