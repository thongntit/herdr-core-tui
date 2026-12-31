//! Project the live Core catalog into Herdr's existing workspace model.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use ratatui::layout::Direction;

use crate::core::catalog::{Catalog, CoreTerminal, DesktopLayout};
use crate::core::desktop::{self, DesktopNode, DesktopNodeKind, SplitDirection};
use crate::core::desktop_sync::{self, Anchor, Placement};
use crate::detect::{self, AgentState};
use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::PaneState;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::{Tab, Workspace};

use super::{App, Mode, ToastKind};

type AdoptedPanes = HashMap<String, (PaneId, PaneState)>;

struct Pending<'a> {
    terminals: HashMap<&'a str, &'a CoreTerminal>,
    adopted: AdoptedPanes,
}

#[derive(Default)]
pub(super) struct DesktopWorkspaceNames {
    documents: BTreeMap<Option<String>, (Option<u64>, Arc<desktop::DesktopDocument>)>,
    spaces: HashMap<String, HashMap<String, Option<String>>>,
    locations: HashMap<String, DesktopLocation>,
    workspaces: HashMap<String, SharedWorkspaceName>,
    rename_sequence: u64,
    tab_renames: HashMap<TerminalId, (u64, String)>,
    rename_in_flight: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
struct DesktopSpaceTarget {
    machine: Option<String>,
    space_id: String,
}

#[derive(Clone)]
struct DesktopLocation {
    space: DesktopSpaceTarget,
    tab_id: String,
    tab_name: Option<String>,
}

#[derive(Default)]
struct SharedWorkspaceName {
    target: Option<DesktopSpaceTarget>,
    applied_name: Option<String>,
    pending_rename: Option<(u64, String)>,
}

impl DesktopWorkspaceNames {
    fn update_documents(
        &mut self,
        layouts: Vec<DesktopLayout>,
        terminals: &[CoreTerminal],
    ) -> bool {
        let owners: HashSet<_> = terminals
            .iter()
            .filter_map(|terminal| terminal.reference.machine_and_id().0)
            .collect();
        let old_len = self.documents.len();
        self.documents.retain(|machine, _| {
            machine
                .as_deref()
                .is_none_or(|machine| owners.contains(machine))
        });
        let mut changed = self.documents.len() != old_len;
        for layout in layouts {
            let Some(value) = layout.value else {
                changed |= self.documents.remove(&layout.machine).is_some();
                continue;
            };
            if self
                .documents
                .get(&layout.machine)
                .is_some_and(|(version, document)| {
                    *version == layout.version && document.raw == value
                })
            {
                continue;
            }
            match desktop::parse_document(value) {
                Ok(mut document) => {
                    if let Some(machine) = layout.machine.as_deref() {
                        document.qualify_terminals(machine);
                    }
                    self.documents
                        .insert(layout.machine, (layout.version, Arc::new(document)));
                    changed = true;
                }
                Err(err) => {
                    tracing::warn!(%err, machine = ?layout.machine, "could not read Herdr Desktop layout");
                }
            }
        }
        if !changed {
            return false;
        }
        self.spaces.clear();
        self.locations.clear();
        // A terminal's own machine takes precedence over a cross-machine
        // reference in the local Desktop document.
        for (machine, (_, document)) in self.documents.iter().rev() {
            let names = self
                .spaces
                .entry(machine.clone().unwrap_or_default())
                .or_default();
            for space in &document.spaces {
                if space.id.is_empty() {
                    continue;
                }
                names.insert(space.id.clone(), label(&space.name));
                for tab in &space.tabs {
                    for address in tab.root.iter().flat_map(DesktopNode::terminal_ids) {
                        if machine.as_deref().is_some_and(|machine| {
                            address
                                .split_once('/')
                                .is_none_or(|(owner, _)| owner != machine)
                        }) {
                            continue;
                        }
                        self.locations.entry(address.to_owned()).or_insert_with(|| {
                            DesktopLocation {
                                space: DesktopSpaceTarget {
                                    machine: machine.clone(),
                                    space_id: space.id.clone(),
                                },
                                tab_id: tab.id.clone(),
                                tab_name: label(&tab.name),
                            }
                        });
                    }
                }
            }
        }
        true
    }

    fn reconcile(
        &mut self,
        workspaces: &mut [Workspace],
        runtimes: &crate::terminal::TerminalRuntimeRegistry,
        live: &HashMap<&crate::core::CoreTerminalRef, &CoreTerminal>,
        sync_tabs: bool,
    ) -> bool {
        if self.workspaces.len() > workspaces.len() {
            let active_ids: HashSet<_> = workspaces.iter().map(|ws| ws.id.as_str()).collect();
            self.workspaces
                .retain(|id, _| active_ids.contains(id.as_str()));
        }
        let mut changed = false;
        for workspace in workspaces {
            for tab in workspace.tabs.iter_mut().filter(|_| sync_tabs) {
                if tab
                    .panes
                    .values()
                    .any(|pane| self.tab_renames.contains_key(&pane.attached_terminal_id))
                {
                    continue;
                }
                let location = tab
                    .panes
                    .get(&tab.root_pane)
                    .into_iter()
                    .chain(tab.panes.values())
                    .find_map(|pane| {
                        let reference =
                            runtimes.get(&pane.attached_terminal_id)?.core_reference()?;
                        self.locations.get(&reference.address)
                    });
                if let Some(location) = location {
                    if tab.custom_name != location.tab_name {
                        tab.custom_name.clone_from(&location.tab_name);
                        changed = true;
                    }
                }
            }
            let space = workspace.tabs.iter().find_map(|tab| {
                tab.panes
                    .get(&tab.root_pane)
                    .into_iter()
                    .chain(tab.panes.values())
                    .find_map(|pane| {
                        let reference =
                            runtimes.get(&pane.attached_terminal_id)?.core_reference()?;
                        let terminal = live.get(reference)?;
                        let (machine, space_id) =
                            if let Some(location) = self.locations.get(&reference.address) {
                                (
                                    location.space.machine.as_deref(),
                                    location.space.space_id.as_str(),
                                )
                            } else {
                                (
                                    reference.machine_and_id().0,
                                    desktop::space_id_from_labels(&terminal.labels)?,
                                )
                            };
                        let name = self
                            .spaces
                            .get(machine.unwrap_or_default())?
                            .get(space_id)?;
                        Some((machine, space_id, name))
                    })
            });
            let Some((machine, space_id, name)) = space else {
                if let Some(state) = self.workspaces.get_mut(&workspace.id) {
                    state.target = None;
                }
                continue;
            };
            let state = self.workspaces.entry(workspace.id.clone()).or_default();
            if !state.target.as_ref().is_some_and(|target| {
                target.machine.as_deref() == machine && target.space_id == space_id
            }) {
                state.target = Some(DesktopSpaceTarget {
                    machine: machine.map(str::to_owned),
                    space_id: space_id.to_owned(),
                });
                if state.pending_rename.is_some() {
                    state.applied_name.clone_from(name);
                }
            }
            // A snapshot can arrive while the local rename is being published.
            if state.pending_rename.is_some() || &state.applied_name == name {
                continue;
            }
            if (name.is_some() || state.applied_name == workspace.custom_name)
                && &workspace.custom_name != name
            {
                workspace.custom_name.clone_from(name);
                changed = true;
            }
            state.applied_name.clone_from(name);
        }
        changed
    }
}

impl App {
    pub(super) fn queue_core_space_rename(&mut self, index: usize, name: &str) {
        if !crate::core::enabled() {
            return;
        }
        let workspace = &self.state.workspaces[index];
        let names = &mut self.core_desktop_names;
        names.rename_sequence += 1;
        names
            .workspaces
            .entry(workspace.id.clone())
            .or_default()
            .pending_rename = Some((names.rename_sequence, name.to_owned()));
    }

    pub(super) fn queue_core_tab_rename(&mut self, ws_idx: usize, tab_idx: usize, name: &str) {
        if !crate::core::enabled() {
            return;
        }
        let tab = &self.state.workspaces[ws_idx].tabs[tab_idx];
        let Some(id) = tab.terminal_id(tab.root_pane) else {
            return;
        };
        let names = &mut self.core_desktop_names;
        names.rename_sequence += 1;
        names
            .tab_renames
            .insert(id.clone(), (names.rename_sequence, name.to_owned()));
    }

    fn start_core_rename(&mut self) {
        let names = &mut self.core_desktop_names;
        if names.rename_in_flight.is_some() {
            return;
        }
        names
            .tab_renames
            .retain(|id, _| self.terminal_runtimes.get(id).is_some());
        let tabs = names
            .tab_renames
            .iter()
            .filter_map(|(id, (sequence, name))| {
                let reference = self.terminal_runtimes.get(id)?.core_reference()?;
                let location = names.locations.get(&reference.address)?;
                Some((
                    &location.space,
                    Some(location.tab_id.as_str()),
                    *sequence,
                    name,
                ))
            });
        let spaces = self.state.workspaces.iter().filter_map(|workspace| {
            let state = names.workspaces.get(&workspace.id)?;
            let (sequence, name) = state.pending_rename.as_ref()?;
            Some((state.target.as_ref()?, None, *sequence, name))
        });
        let Some((target, tab_id, sequence, name)) = spaces
            .chain(tabs)
            .min_by_key(|(_, _, sequence, _)| *sequence)
        else {
            return;
        };
        names.rename_in_flight = Some(sequence);
        let tab_id = tab_id.map(str::to_owned);
        let (target, name) = (target.clone(), name.clone());
        let events = self.event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let machine = target.machine.as_deref();
            let result = match tab_id {
                Some(id) => desktop_sync::rename_tab(machine, &target.space_id, &id, &name),
                None => desktop_sync::rename_space(machine, &target.space_id, &name),
            }
            .map_err(|err| err.to_string());
            let _ = events.blocking_send(AppEvent::CoreRenameFinished(result));
        });
    }

    pub(super) fn finish_core_rename(&mut self, result: Result<(), String>) -> bool {
        let Some(sequence) = self.core_desktop_names.rename_in_flight.take() else {
            return false;
        };
        self.core_desktop_names
            .tab_renames
            .retain(|_, (id, _)| *id != sequence);
        for state in self.core_desktop_names.workspaces.values_mut() {
            if state
                .pending_rename
                .as_ref()
                .is_some_and(|(id, _)| *id == sequence)
            {
                state.pending_rename = None;
            }
        }
        let Err(context) = result else {
            return false;
        };
        tracing::warn!(%context, "could not rename shared Desktop item");
        let previous = self.state.toast.take();
        self.state.toast = Some(super::state::ToastNotification {
            kind: ToastKind::NeedsAttention,
            title: "Could not sync Desktop name".into(),
            context,
            position: None,
            target: None,
        });
        self.sync_toast_deadline(previous);
        true
    }

    pub(crate) fn apply_core_catalog(&mut self, update: Result<Catalog, String>) -> bool {
        let catalog = match update {
            Ok(catalog) => catalog,
            Err(err) => {
                self.core_machines.clear();
                self.core_desktop_names.documents.clear();
                self.core_desktop_names.spaces.clear();
                self.core_desktop_names.locations.clear();
                let previous = self.state.toast.take();
                self.state.toast = Some(super::state::ToastNotification {
                    kind: ToastKind::NeedsAttention,
                    title: "Herdr Core disconnected".into(),
                    context: err,
                    position: None,
                    target: None,
                });
                self.sync_toast_deadline(previous);
                return true;
            }
        };
        let live: HashMap<_, _> = catalog
            .terminals
            .iter()
            .map(|terminal| (&terminal.reference, terminal))
            .collect();
        let mut attached: HashMap<_, _> = self
            .terminal_runtimes
            .iter()
            .filter_map(|(id, runtime)| Some((runtime.core_reference()?.clone(), id.clone())))
            .collect();
        let by_id: HashMap<_, _> = attached
            .iter()
            .map(|(reference, id)| (id, reference))
            .collect();
        let panes: Vec<_> = self
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .flat_map(|tab| tab.panes.iter())
            .filter_map(|(pane, state)| {
                let id = &state.attached_terminal_id;
                Some((*pane, id.clone(), (*by_id.get(id)?).clone()))
            })
            .collect();
        let mut changed = false;
        for (pane, id, reference) in panes {
            if let Some(core) = live.get(&reference) {
                changed |= self.update_core_terminal(pane, &id, core);
            } else if self
                .terminal_runtimes
                .get(&id)
                .and_then(TerminalRuntime::core_attached_at)
                .is_some_and(|attached_at| attached_at < catalog.observed_at)
            {
                // A list taken before a just-created pane appeared can arrive
                // after creation. Only snapshots started after our attach may
                // remove it. Dropping here detaches without issuing a kill.
                self.terminal_runtimes.remove(&id);
                self.state.handle_app_event(AppEvent::PaneDied {
                    pane_id: pane,
                    exit_reason: crate::platform::ChildExitReason::Exited,
                });
                changed = true;
            }
        }

        let layout_changed = self
            .core_desktop_names
            .update_documents(catalog.layouts, &catalog.terminals);
        let (adopted, active_adopted) = self.adopt_remote_fallbacks(&live, &mut attached);
        let mut pending = Pending {
            terminals: catalog
                .terminals
                .iter()
                .filter(|terminal| !attached.contains_key(&terminal.reference))
                .map(|terminal| (terminal.reference.address.as_str(), terminal))
                .collect(),
            adopted,
        };
        let previous_count = pending.terminals.len();
        let needs_placement = catalog
            .terminals
            .iter()
            .any(CoreTerminal::needs_desktop_placement);
        if !pending.terminals.is_empty() {
            let documents: Vec<_> = self
                .core_desktop_names
                .documents
                .iter()
                .rev()
                .map(|(machine, (_, doc))| (machine.clone(), Arc::clone(doc)))
                .collect();
            let locations = self.core_desktop_names.locations.clone();
            for (machine, document) in documents {
                self.import_desktop_tabs(
                    machine.as_deref(),
                    &document,
                    &locations,
                    &catalog.terminals,
                    &attached,
                    &mut pending,
                );
            }
            // A terminal created by `hc run` can have no Desktop placement.
            // Give it a normal Herdr workspace so it is always reachable.
            for core in &catalog.terminals {
                if let Some((root, pane)) =
                    self.take_core_pane(&core.reference.address, &mut pending)
                {
                    let (pane_id, pane_state) = pane;
                    let tab = self.core_tab(None, root, vec![(pane_id, pane_state)]);
                    let ws = fallback_workspace(core, tab);
                    self.state.workspaces.push(ws);
                    self.emit_workspace_open_events(self.state.workspaces.len() - 1);
                }
            }
        }
        if let Some(pane) = active_adopted {
            let target =
                self.state
                    .workspaces
                    .iter()
                    .enumerate()
                    .find_map(|(ws_idx, workspace)| {
                        Some((ws_idx, workspace.find_tab_index_for_pane(pane)?))
                    });
            if let Some((ws_idx, tab_idx)) = target {
                self.state.switch_workspace_tab(ws_idx, tab_idx);
                self.state.workspaces[ws_idx].tabs[tab_idx]
                    .layout
                    .focus_pane(pane);
            }
        }
        let attached_new_terminals = pending.terminals.len() != previous_count;
        if attached_new_terminals
            && self.state.active.is_none()
            && !self.state.workspaces.is_empty()
        {
            self.state.switch_workspace(0);
            if self.state.mode == Mode::Navigate {
                self.state.mode = Mode::Terminal;
            }
        }
        let names_changed = self.core_desktop_names.reconcile(
            &mut self.state.workspaces,
            &self.terminal_runtimes,
            &live,
            layout_changed || attached_new_terminals,
        );
        let order_changed =
            (layout_changed || attached_new_terminals) && self.restore_remote_desktop_order();
        if attached_new_terminals || names_changed || order_changed {
            self.schedule_session_save();
            changed = true;
        }
        if needs_placement && !self.core_placement_in_flight {
            self.start_core_placement(&live);
        }
        self.start_core_rename();
        // Keep machine membership out of the render loop. A state-only change
        // (e.g. an empty machine reconnecting) also needs a new snapshot.
        let mut machines = catalog.machines;
        let mut indices = HashMap::new();
        for (idx, machine) in machines.iter_mut().enumerate() {
            machine.workspace_ids.clear();
            indices.insert(machine.name.clone(), idx);
        }
        for (idx, workspace) in self.state.workspaces.iter().enumerate() {
            let Some(name) = workspace
                .focused_pane_id()
                .and_then(|pane| self.core_machine_for_pane(idx, pane))
            else {
                continue;
            };
            // Older Core versions may only return qualified terminal addresses.
            let owner = *indices.entry(name.to_owned()).or_insert_with(|| {
                machines.push(crate::core::CoreMachine {
                    name: name.to_owned(),
                    state: "connected".into(),
                    workspace_ids: Vec::new(),
                });
                machines.len() - 1
            });
            machines[owner].workspace_ids.push(workspace.id.clone());
        }
        if machines != self.core_machines {
            self.core_machines = machines;
            changed = true;
        }
        changed
    }

    // Restored workspaces and newly imported tabs can arrive in different
    // batches. Use the owning Desktop document's order for both.
    fn restore_remote_desktop_order(&mut self) -> bool {
        self.core_desktop_names
            .restore_order(&mut self.state, |id| {
                self.terminal_runtimes
                    .get(id)?
                    .core_reference()
                    .map(|reference| reference.address.as_str())
            })
    }
}

impl DesktopWorkspaceNames {
    fn restore_order<'a>(
        &self,
        state: &mut super::state::AppState,
        address: impl Fn(&TerminalId) -> Option<&'a str>,
    ) -> bool {
        let mut changed = false;
        for (machine, (_, document)) in &self.documents {
            let Some(machine) = machine.as_deref() else {
                continue;
            };
            let mut ordered = Vec::new();
            for space in &document.spaces {
                let Some(workspace) = state.workspaces.iter_mut().find(|workspace| {
                    self.workspaces
                        .get(&workspace.id)
                        .and_then(|state| state.target.as_ref())
                        .is_some_and(|target| {
                            target.machine.as_deref() == Some(machine)
                                && target.space_id == space.id
                        })
                }) else {
                    continue;
                };
                ordered.push(workspace.id.clone());
                let mut next = 0;
                for desktop_tab in &space.tabs {
                    let Some(index) = workspace.tabs.iter().position(|tab| {
                        tab.panes.values().any(|pane| {
                            address(&pane.attached_terminal_id)
                                .and_then(|address| self.locations.get(address))
                                .is_some_and(|location| {
                                    location.space.machine.as_deref() == Some(machine)
                                        && location.space.space_id == space.id
                                        && location.tab_id == desktop_tab.id
                                })
                        })
                    }) else {
                        continue;
                    };
                    if index >= next {
                        changed |= workspace.move_tab(index, next);
                        next += 1;
                    }
                }
            }
            let current = state
                .workspaces
                .iter()
                .filter(|workspace| ordered.contains(&workspace.id))
                .map(|workspace| &workspace.id);
            if !current.eq(ordered.iter()) {
                changed |= state.move_workspace_block(&ordered, None);
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unnamed_remote_terminal_uses_folder_without_publishing_its_address() {
        let mut terminal: CoreTerminal = serde_json::from_value(json!({
            "address": "macbook-chotot/t36", "created_ms": 1,
            "cwd": "/remote/chotot-knowledge", "rows": 24, "cols": 80,
            "labels": {"herdr-core-tui": "1"}
        }))
        .unwrap();
        let tab = || Workspace::test_new("fixture").tabs.remove(0);
        let workspace = fallback_workspace(&terminal, tab());
        assert_eq!(workspace.display_name(), "chotot-knowledge");
        assert_eq!(workspace.custom_name, None);
        terminal.name = Some("Review".into());
        assert_eq!(
            fallback_workspace(&terminal, tab()).display_name(),
            "Review"
        );
    }

    #[test]
    fn restored_remote_spaces_and_tabs_follow_desktop_order_and_keep_focus() {
        let mut state = super::super::state::AppState::test_new();
        let mut names = DesktopWorkspaceNames::default();
        let mut addresses = HashMap::new();
        for machine in ["build", "other"] {
            let value = json!({"spaces": [
                {"id":"first","tabs":[
                    {"id":"a","root":{"type":"block","content":{"terminal":"t1"}}},
                    {"id":"b","root":{"type":"block","content":{"terminal":"t2"}}}
                ]},
                {"id":"second","tabs":[{"id":"c"}]}
            ]});
            let mut document = desktop::parse_document(value).unwrap();
            document.qualify_terminals(machine);
            names
                .documents
                .insert(Some(machine.into()), (Some(1), Arc::new(document)));
            for space_id in ["second", "first"] {
                let mut workspace = Workspace::test_new(&format!("{machine}/{space_id}"));
                let space = DesktopSpaceTarget {
                    machine: Some(machine.into()),
                    space_id: space_id.into(),
                };
                if space_id == "first" {
                    workspace.test_add_tab(Some("a"));
                    for (tab, (tab_id, id)) in workspace.tabs.iter().zip([("b", "t2"), ("a", "t1")])
                    {
                        let address = format!("{machine}/{id}");
                        addresses.insert(
                            tab.terminal_id(tab.root_pane).unwrap().clone(),
                            address.clone(),
                        );
                        names.locations.insert(
                            address,
                            DesktopLocation {
                                space: space.clone(),
                                tab_id: tab_id.into(),
                                tab_name: None,
                            },
                        );
                    }
                }
                names.workspaces.insert(
                    workspace.id.clone(),
                    SharedWorkspaceName {
                        target: Some(space),
                        ..Default::default()
                    },
                );
                state.workspaces.push(workspace);
            }
        }
        state.active = Some(1);
        state.selected = 2;
        let order = |state: &mut super::super::state::AppState| {
            names.restore_order(state, |id| addresses.get(id).map(String::as_str))
        };
        assert!(order(&mut state));
        assert!(!order(&mut state));
        for (pair, machine) in state.workspaces.chunks_exact(2).zip(["build", "other"]) {
            assert_eq!(
                pair[0].custom_name.as_deref(),
                Some(format!("{machine}/first").as_str())
            );
            assert_eq!(pair[0].tabs[0].custom_name.as_deref(), Some("a"));
            assert_eq!(pair[0].active_tab_index(), 1);
        }
        assert_eq!(state.active, Some(0));
        assert_eq!(state.selected, 3);
    }
}

impl App {
    // Before remote Desktop documents were available, each claimed terminal
    // could have been restored in a synthetic workspace of its own. Reuse the
    // pane and its live attachment when the layout becomes available.
    fn adopt_remote_fallbacks(
        &mut self,
        live: &HashMap<&crate::core::CoreTerminalRef, &CoreTerminal>,
        attached: &mut HashMap<crate::core::CoreTerminalRef, TerminalId>,
    ) -> (AdoptedPanes, Option<PaneId>) {
        let candidates: Vec<_> = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .filter_map(|(idx, workspace)| {
                let [tab] = workspace.tabs.as_slice() else {
                    return None;
                };
                if workspace.worktree_space.is_some()
                    || tab.custom_name.is_some()
                    || tab.panes.len() != 1
                    || self
                        .core_desktop_names
                        .workspaces
                        .get(&workspace.id)
                        .is_some_and(|previous| previous.target.is_some())
                {
                    return None;
                }
                let reference = self
                    .terminal_runtimes
                    .get(tab.terminal_id(tab.root_pane)?)?
                    .core_reference()?;
                let machine = reference.machine_and_id().0?;
                let core = live.get(reference)?;
                let location = self.core_desktop_names.locations.get(&reference.address)?;
                if location.space.machine.as_deref() != Some(machine)
                    || (workspace.custom_name != core.name.as_deref().and_then(label)
                        && workspace.custom_name.as_deref() != Some(reference.address.as_str()))
                {
                    return None;
                }
                let (_, document) = self
                    .core_desktop_names
                    .documents
                    .get(&location.space.machine)?;
                let space = document
                    .spaces
                    .iter()
                    .find(|space| space.id == location.space.space_id)?;
                if space.tabs.len() == 1
                    && space.tabs[0].name.trim().is_empty()
                    && space.tabs[0]
                        .root
                        .iter()
                        .flat_map(DesktopNode::terminal_ids)
                        .count()
                        == 1
                {
                    return None;
                }
                Some((idx, tab.root_pane, reference.clone()))
            })
            .collect();
        let mut adopted = AdoptedPanes::new();
        let mut active_adopted = None;
        let previous_active = self.state.active;
        let mut closed = Vec::new();
        for (idx, pane, reference) in candidates {
            let public_id = self.public_pane_id(idx, pane);
            let Some(taken) = self.state.workspaces[idx].take_pane_for_move(pane) else {
                continue;
            };
            if let Some(public_id) = public_id {
                self.state.public_pane_id_aliases.insert(public_id, pane);
            }
            if previous_active == Some(idx) {
                active_adopted = Some(pane);
            }
            attached.remove(&reference);
            adopted.insert(reference.address, (pane, taken.moved.pane_state));
            closed.push(idx);
        }
        if !closed.is_empty() {
            self.state.close_workspaces(closed);
        }
        (adopted, active_adopted)
    }

    pub(super) fn core_machine_for_workspace(&self, ws_idx: usize) -> Option<&str> {
        let pane = self.state.workspaces.get(ws_idx)?.focused_pane_id()?;
        self.core_machine_for_pane(ws_idx, pane)
    }

    pub(super) fn core_machine_for_pane(&self, ws_idx: usize, pane: PaneId) -> Option<&str> {
        let workspace = self.state.workspaces.get(ws_idx)?;
        let tab = workspace
            .tabs
            .get(workspace.find_tab_index_for_pane(pane)?)?;
        let reference = self
            .terminal_runtimes
            .get(tab.terminal_id(pane)?)?
            .core_reference()?;
        reference.machine_and_id().0
    }

    fn start_core_placement(
        &mut self,
        live: &HashMap<&crate::core::CoreTerminalRef, &CoreTerminal>,
    ) {
        let mut locations = HashMap::new();
        for (address, location) in &self.core_desktop_names.locations {
            let owner = address.split_once('/').map(|(machine, _)| machine);
            if location.space.machine.as_deref() == owner {
                locations.insert(
                    address.as_str(),
                    (location.space.space_id.clone(), location.tab_id.clone()),
                );
            }
        }
        for terminal in live.values() {
            if let Some(membership) = desktop::membership_from_labels(&terminal.labels) {
                locations
                    .entry(terminal.reference.address.as_str())
                    .or_insert((membership.space_id, membership.tab_id));
            }
        }

        let lookup = |tab: &Tab, pane: PaneId| {
            let runtime = self.terminal_runtimes.get(tab.terminal_id(pane)?)?;
            live.get(runtime.core_reference()?).copied()
        };
        let mut placements = Vec::new();
        for workspace in &self.state.workspaces {
            let mut by_machine = BTreeMap::<_, BTreeMap<_, Vec<_>>>::new();
            for (tab_idx, tab) in workspace.tabs.iter().enumerate() {
                for pane in tab.layout.pane_ids() {
                    if let Some(core) = lookup(tab, pane) {
                        by_machine
                            .entry(core.reference.machine_and_id().0)
                            .or_default()
                            .entry(tab_idx)
                            .or_default()
                            .push((pane, core));
                    }
                }
            }
            for tabs in by_machine.into_values() {
                let Some((_, first_terminal)) =
                    tabs.values().next().and_then(|panes| panes.first())
                else {
                    continue;
                };
                let fallback_space = tabs
                    .values()
                    .flatten()
                    .find_map(|(_, core)| {
                        locations
                            .get(core.reference.address.as_str())
                            .map(|(space, _)| space.clone())
                    })
                    .unwrap_or_else(|| desktop_id("sp", first_terminal));

                for (tab_idx, records) in tabs {
                    let tab = &workspace.tabs[tab_idx];
                    let Some((_, first_terminal)) = records.first() else {
                        continue;
                    };
                    let (space_id, tab_id) = records
                        .iter()
                        .find_map(|(_, core)| locations.get(core.reference.address.as_str()))
                        .cloned()
                        .unwrap_or_else(|| {
                            (fallback_space.clone(), desktop_id("tb", first_terminal))
                        });
                    let addresses: HashMap<_, _> = records
                        .iter()
                        .map(|(pane, core)| (*pane, core.reference.machine_and_id().1))
                        .collect();
                    placements.extend(
                        records
                            .into_iter()
                            .filter(|(_, core)| core.needs_desktop_placement())
                            .map(|(pane, core)| {
                                let (_, anchor) = core_anchor(tab.layout.root(), pane, &addresses);
                                Placement {
                                    terminal: core.reference.clone(),
                                    space_id: space_id.clone(),
                                    space_name: workspace.custom_name.clone().unwrap_or_default(),
                                    folder: workspace.identity_cwd.to_string_lossy().into_owned(),
                                    tab_id: tab_id.clone(),
                                    tab_name: tab.custom_name.clone().unwrap_or_default(),
                                    anchor,
                                }
                            }),
                    );
                }
            }
        }
        if placements.is_empty() {
            return;
        }
        self.core_placement_in_flight = true;
        let events = self.event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = desktop_sync::publish(placements).map_err(|err| err.to_string());
            let _ = events.blocking_send(AppEvent::CorePlacementFinished(result));
        });
    }

    fn update_core_terminal(&mut self, pane: PaneId, id: &TerminalId, core: &CoreTerminal) -> bool {
        let Some(terminal) = self.state.terminals.get_mut(id) else {
            return false;
        };
        let cwd = core.current_cwd();
        let cwd_changed = terminal.cwd != cwd;
        if cwd_changed {
            terminal.cwd = cwd.to_owned();
            if let Some(runtime) = self.terminal_runtimes.get(id) {
                runtime.update_core_cwd(cwd);
            }
        }
        let title = label(&core.title);
        let title_changed = terminal.set_terminal_title(title).stripped_changed;
        let status = core.status.as_ref();
        let agent = status
            .and_then(|status| detect::parse_agent_label(&status.app))
            .or_else(|| core.foreground_agent());
        let state = match status.map(|status| status.state.as_str()) {
            Some("working") => AgentState::Working,
            Some("blocked" | "error") => AgentState::Blocked,
            Some("done" | "idle") => AgentState::Idle,
            _ => AgentState::Unknown,
        };
        let agent_changed = terminal.detected_agent != agent || terminal.fallback_state != state;
        if agent_changed {
            let _ = self.event_tx.try_send(AppEvent::StateChanged {
                pane_id: pane,
                agent,
                state,
                visible_blocker: state == AgentState::Blocked,
                visible_working: state == AgentState::Working,
                process_exited: false,
                observed_at: Instant::now(),
            });
        }
        cwd_changed || title_changed || agent_changed
    }

    fn import_desktop_tabs(
        &mut self,
        machine: Option<&str>,
        document: &desktop::DesktopDocument,
        locations: &HashMap<String, DesktopLocation>,
        terminals: &[CoreTerminal],
        attached: &HashMap<crate::core::CoreTerminalRef, TerminalId>,
        pending: &mut Pending<'_>,
    ) {
        for space in &document.spaces {
            let existing_ids: HashSet<_> = terminals
                .iter()
                .filter(|core| {
                    if let Some(location) = locations.get(&core.reference.address) {
                        location.space.machine.as_deref() == machine
                            && location.space.space_id == space.id
                    } else {
                        core.reference.machine_and_id().0 == machine
                            && desktop::space_id_from_labels(&core.labels) == Some(&space.id)
                    }
                })
                .filter_map(|core| attached.get(&core.reference))
                .collect();
            let mut ws_idx = self.state.workspaces.iter().position(|workspace| {
                workspace.tabs.iter().any(|tab| {
                    tab.panes
                        .values()
                        .any(|pane| existing_ids.contains(&pane.attached_terminal_id))
                })
            });
            for desktop_tab in &space.tabs {
                let root_ids: HashSet<_> = desktop_tab
                    .root
                    .iter()
                    .flat_map(DesktopNode::terminal_ids)
                    .filter(|address| {
                        locations.get(*address).is_some_and(|location| {
                            location.space.machine.as_deref() == machine
                                && location.space.space_id == space.id
                                && location.tab_id == desktop_tab.id
                        })
                    })
                    .collect();
                let reusable =
                    ws_idx.and_then(|idx| {
                        self.state.workspaces[idx].tabs.iter().enumerate().find_map(
                            |(tab_idx, tab)| {
                                let pane_ids = tab
                                    .layout
                                    .pane_ids()
                                    .into_iter()
                                    .map(|pane| {
                                        let runtime =
                                            self.terminal_runtimes.get(tab.terminal_id(pane)?)?;
                                        let address = &runtime.core_reference()?.address;
                                        root_ids
                                            .contains(address.as_str())
                                            .then(|| (address.clone(), pane))
                                    })
                                    .collect::<Option<HashMap<_, _>>>()?;
                                Some((idx, tab_idx, pane_ids))
                            },
                        )
                    });
                let mut reused = reusable
                    .as_ref()
                    .map(|(_, _, panes)| panes.clone())
                    .unwrap_or_default();
                let mut panes = Vec::new();
                let mut root = desktop_tab.root.as_ref().and_then(|node| {
                    self.attach_desktop_node(node, &root_ids, pending, &mut panes, &mut reused)
                });
                // Labels can arrive before Desktop records its new tree leaf.
                let absent = terminals.iter().filter(|core| {
                    core.reference.machine_and_id().0 == machine
                        && !locations.contains_key(&core.reference.address)
                        && desktop::membership_from_labels(&core.labels).is_some_and(|membership| {
                            membership.space_id == space.id && membership.tab_id == desktop_tab.id
                        })
                });
                for core in absent {
                    if let Some((extra, pane)) =
                        self.take_core_pane(&core.reference.address, pending)
                    {
                        panes.push(pane);
                        root = Some(match root.take() {
                            Some(first) => split(Direction::Horizontal, 0.5, first, extra),
                            None => extra,
                        });
                    }
                }
                let Some(root) = root else {
                    continue;
                };
                if panes.is_empty() {
                    continue;
                }
                if let Some((idx, tab_idx, _)) = reusable {
                    self.state.workspaces[idx].extend_core_tab(tab_idx, root, panes);
                    continue;
                }
                let tab = self.core_tab(label(&desktop_tab.name), root, panes);
                if let Some(index) = ws_idx {
                    self.state.workspaces[index].append_core_tab(tab);
                } else {
                    let cwd = (!space.folder.is_empty())
                        .then(|| PathBuf::from(&space.folder))
                        .or_else(|| {
                            tab.terminal_id(tab.root_pane)
                                .and_then(|id| self.state.terminals.get(id))
                                .map(|state| state.cwd.clone())
                        })
                        .unwrap_or_else(|| PathBuf::from("/"));
                    let ws = Workspace::from_tab(label(&space.name), cwd, tab);
                    self.state.workspaces.push(ws);
                    ws_idx = Some(self.state.workspaces.len() - 1);
                    self.emit_workspace_open_events(self.state.workspaces.len() - 1);
                }
            }
        }
    }

    fn attach_desktop_node(
        &mut self,
        node: &DesktopNode,
        root_ids: &HashSet<&str>,
        pending: &mut Pending<'_>,
        panes: &mut Vec<(PaneId, PaneState)>,
        reused: &mut HashMap<String, PaneId>,
    ) -> Option<Node> {
        match &node.kind {
            DesktopNodeKind::Terminal { terminal_id } => {
                if !root_ids.contains(terminal_id.as_str()) {
                    return None;
                }
                if let Some(pane) = reused.remove(terminal_id) {
                    return Some(Node::Pane(pane));
                }
                let (node, pane) = self.take_core_pane(terminal_id, pending)?;
                panes.push(pane);
                Some(node)
            }
            DesktopNodeKind::Split {
                direction,
                children,
                weights,
            } => {
                let direction = match direction {
                    SplitDirection::Row => Direction::Horizontal,
                    SplitDirection::Column => Direction::Vertical,
                };
                let mut nodes = children
                    .iter()
                    .zip(weights)
                    .filter_map(|(child, weight)| {
                        self.attach_desktop_node(child, root_ids, pending, panes, reused)
                            .map(|child| (child, *weight))
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev();
                let (last, weight) = nodes.next()?;
                let (node, _) = nodes.fold((last, weight), |(second, total), (first, weight)| {
                    let total = total + weight;
                    (
                        split(direction, (weight / total) as f32, first, second),
                        total,
                    )
                });
                Some(node)
            }
            DesktopNodeKind::Opaque => None,
        }
    }

    fn take_core_pane(
        &mut self,
        address: &str,
        pending: &mut Pending<'_>,
    ) -> Option<(Node, (PaneId, PaneState))> {
        let core = *pending.terminals.get(address)?;
        if let Some((pane, state)) = pending.adopted.remove(address) {
            pending.terminals.remove(address);
            return Some((Node::Pane(pane), (pane, state)));
        }
        let id = PaneId::alloc();
        let runtime = TerminalRuntime::attach_core(
            id,
            core,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.state.host_terminal_appearance,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        )
        .inspect_err(|err| tracing::warn!(terminal = %address, %err, "could not open Core pane"))
        .ok()?;
        pending.terminals.remove(address);
        let terminal_id = TerminalId::alloc();
        let mut terminal = TerminalState::new(terminal_id.clone(), core.current_cwd().to_owned());
        if let Some(name) = core.name.as_deref().and_then(label) {
            terminal.set_manual_label(name);
        }
        self.state.terminals.insert(terminal_id.clone(), terminal);
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        Some((Node::Pane(id), (id, PaneState::new(terminal_id))))
    }

    fn core_tab(&self, name: Option<String>, root: Node, panes: Vec<(PaneId, PaneState)>) -> Tab {
        let root_pane = panes[0].0;
        Tab {
            custom_name: name,
            number: 1,
            root_pane,
            layout: TileLayout::from_saved(root, root_pane),
            panes: panes.into_iter().collect(),
            #[cfg(test)]
            runtimes: HashMap::new(),
            zoomed: false,
            events: self.event_tx.clone(),
            render_notify: self.render_notify.clone(),
            render_dirty: self.render_dirty.clone(),
        }
    }
}

fn label(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.chars().filter(|c| !c.is_control()).collect())
}

fn split(direction: Direction, ratio: f32, first: Node, second: Node) -> Node {
    Node::Split {
        direction,
        ratio,
        first: Box::new(first),
        second: Box::new(second),
    }
}

fn fallback_workspace(core: &CoreTerminal, tab: Tab) -> Workspace {
    // Leave unnamed spaces automatic so a temporary address never becomes
    // a custom name in the shared Desktop document.
    let name = core.name.as_deref().and_then(label);
    Workspace::from_tab(name, core.current_cwd().to_owned(), tab)
}

fn desktop_id(prefix: &str, core: &CoreTerminal) -> String {
    format!(
        "{prefix}-hct-{}-{:x}",
        core.reference.address, core.reference.created_ms
    )
}

fn core_anchor(
    node: &Node,
    target: PaneId,
    addresses: &HashMap<PaneId, &str>,
) -> (bool, Option<Anchor>) {
    match node {
        Node::Pane(id) => (*id == target, None),
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let (in_first, anchor) = core_anchor(first, target, addresses);
            let (found, anchor, neighbour) = if in_first {
                (true, anchor, second.as_ref())
            } else {
                let (found, anchor) = core_anchor(second, target, addresses);
                (found, anchor, first.as_ref())
            };
            if !found {
                return (false, None);
            }
            (
                true,
                anchor.or_else(|| {
                    let terminal = first_core_address(neighbour, addresses)?.to_owned();
                    let ratio = if in_first { *ratio } else { 1.0 - *ratio };
                    Some(Anchor {
                        terminal,
                        direction: *direction,
                        ratio,
                        before: in_first,
                    })
                }),
            )
        }
    }
}

fn first_core_address<'a>(node: &Node, addresses: &HashMap<PaneId, &'a str>) -> Option<&'a str> {
    match node {
        Node::Pane(id) => addresses.get(id).copied(),
        Node::Split { first, second, .. } => {
            first_core_address(first, addresses).or_else(|| first_core_address(second, addresses))
        }
    }
}
