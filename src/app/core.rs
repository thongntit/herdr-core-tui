//! Project the live Core catalog into Herdr's existing workspace model.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use ratatui::layout::Direction;

use crate::core::catalog::{Catalog, CoreTerminal};
use crate::core::desktop::{self, DesktopNode, DesktopNodeKind, SplitDirection};
use crate::core::desktop_sync::{self, Anchor, Placement};
use crate::detect::{self, AgentState};
use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::PaneState;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};
use crate::workspace::{Tab, Workspace};

use super::{App, Mode, ToastKind};

type Pending<'a> = HashMap<&'a str, &'a CoreTerminal>;

#[derive(Default)]
pub(super) struct DesktopWorkspaceNames {
    version: Option<u64>,
    spaces: HashMap<String, Option<String>>,
    terminal_spaces: HashMap<String, String>,
    workspaces: HashMap<String, SharedWorkspaceName>,
    rename_sequence: u64,
    rename_in_flight: Option<(String, u64)>,
}

#[derive(Default)]
struct SharedWorkspaceName {
    space_id: Option<String>,
    applied_name: Option<String>,
    pending_rename: Option<(u64, String)>,
}

impl DesktopWorkspaceNames {
    fn index(&mut self, document: Option<&desktop::DesktopDocument>, version: Option<u64>) {
        self.version = version;
        self.spaces.clear();
        self.terminal_spaces.clear();
        for space in document.into_iter().flat_map(|doc| &doc.spaces) {
            if space.id.is_empty() {
                continue;
            }
            self.spaces.insert(space.id.clone(), label(&space.name));
            for tab in &space.tabs {
                for address in tab.root.iter().flat_map(DesktopNode::terminal_ids) {
                    self.terminal_spaces
                        .entry(address.to_owned())
                        .or_insert_with(|| space.id.clone());
                }
            }
        }
    }

    fn reconcile(
        &mut self,
        workspaces: &mut [Workspace],
        runtimes: &crate::terminal::TerminalRuntimeRegistry,
        live: &HashMap<&crate::core::CoreTerminalRef, &CoreTerminal>,
    ) -> bool {
        if self.workspaces.len() > workspaces.len() {
            let active_ids: HashSet<_> = workspaces.iter().map(|ws| ws.id.as_str()).collect();
            self.workspaces
                .retain(|id, _| active_ids.contains(id.as_str()));
        }
        let mut changed = false;
        for workspace in workspaces {
            let space = workspace.tabs.iter().find_map(|tab| {
                tab.panes
                    .get(&tab.root_pane)
                    .into_iter()
                    .chain(tab.panes.values())
                    .find_map(|pane| {
                        let reference =
                            runtimes.get(&pane.attached_terminal_id)?.core_reference()?;
                        let terminal = live.get(reference)?;
                        self.terminal_spaces
                            .get(&reference.address)
                            .map(String::as_str)
                            .or_else(|| desktop::space_id_from_labels(&terminal.labels))
                            .and_then(|id| self.spaces.get_key_value(id))
                    })
            });
            let Some((space_id, name)) = space else {
                if let Some(state) = self.workspaces.get_mut(&workspace.id) {
                    state.space_id = None;
                }
                continue;
            };
            let state = self.workspaces.entry(workspace.id.clone()).or_default();
            if state.space_id.as_ref() != Some(space_id) {
                state.space_id = Some(space_id.clone());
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

    fn start_core_space_rename(&mut self) {
        let names = &mut self.core_desktop_names;
        if names.rename_in_flight.is_some() {
            return;
        }
        let next = self.state.workspaces.iter().filter_map(|workspace| {
            let state = names.workspaces.get(&workspace.id)?;
            let (sequence, name) = state.pending_rename.as_ref()?;
            Some((&workspace.id, state.space_id.as_ref()?, *sequence, name))
        });
        let Some((workspace_id, space_id, sequence, name)) =
            next.min_by_key(|(_, _, sequence, _)| *sequence)
        else {
            return;
        };
        names.rename_in_flight = Some((workspace_id.clone(), sequence));
        let (space_id, name) = (space_id.clone(), name.clone());
        let events = self.event_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result =
                desktop_sync::rename_space(&space_id, &name).map_err(|err| err.to_string());
            let _ = events.blocking_send(AppEvent::CoreSpaceRenameFinished(result));
        });
    }

    pub(super) fn finish_core_space_rename(&mut self, result: Result<(), String>) -> bool {
        let Some((workspace_id, sequence)) = self.core_desktop_names.rename_in_flight.take() else {
            return false;
        };
        if let Some(state) = self.core_desktop_names.workspaces.get_mut(&workspace_id) {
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
        tracing::warn!(%context, "could not rename shared Desktop space");
        let previous = self.state.toast.take();
        self.state.toast = Some(super::state::ToastNotification {
            kind: ToastKind::NeedsAttention,
            title: "Could not rename Desktop space".into(),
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
                self.core_desktop_names.version = None;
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
        let attached: HashMap<_, _> = self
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

        let mut pending: Pending<'_> = catalog
            .terminals
            .iter()
            .filter(|terminal| !attached.contains_key(&terminal.reference))
            .map(|terminal| (terminal.reference.address.as_str(), terminal))
            .collect();
        let previous_count = pending.len();
        let needs_placement = catalog
            .terminals
            .iter()
            .any(CoreTerminal::needs_desktop_placement);
        let refresh_names = catalog.desktop_version.is_none()
            || catalog.desktop_version != self.core_desktop_names.version;
        let document = if !pending.is_empty() || needs_placement || refresh_names {
            catalog.desktop.and_then(|layout| {
                desktop::parse_document(layout)
                    .inspect_err(|err| tracing::warn!(%err, "could not read Herdr Desktop layout"))
                    .ok()
            })
        } else {
            None
        };
        if refresh_names {
            self.core_desktop_names
                .index(document.as_ref(), catalog.desktop_version);
        }
        if !pending.is_empty() {
            if let Some(document) = document.as_ref() {
                self.import_desktop_tabs(document, &catalog.terminals, &attached, &mut pending);
            }
            // A terminal created by `hc run` can have no Desktop placement.
            // Give it a normal Herdr workspace so it is always reachable.
            for core in &catalog.terminals {
                if let Some((root, pane)) =
                    self.take_core_pane(&core.reference.address, &mut pending)
                {
                    let label = core
                        .name
                        .as_deref()
                        .and_then(label)
                        .or_else(|| Some(core.reference.address.clone()));
                    let (pane_id, pane_state) = pane;
                    let tab = self.core_tab(None, root, vec![(pane_id, pane_state)]);
                    let ws = Workspace::from_tab(label, core.current_cwd().to_owned(), tab);
                    self.state.workspaces.push(ws);
                    self.emit_workspace_open_events(self.state.workspaces.len() - 1);
                }
            }
        }
        let attached_new_terminals = pending.len() != previous_count;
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
        );
        if attached_new_terminals || names_changed {
            self.schedule_session_save();
            changed = true;
        }
        if needs_placement && !self.core_placement_in_flight {
            self.start_core_placement(document.as_ref(), &live);
        }
        self.start_core_space_rename();
        changed
    }

    fn start_core_placement(
        &mut self,
        existing: Option<&desktop::DesktopDocument>,
        live: &HashMap<&crate::core::CoreTerminalRef, &CoreTerminal>,
    ) {
        let mut locations = HashMap::new();
        for space in existing.into_iter().flat_map(|doc| &doc.spaces) {
            for tab in &space.tabs {
                for id in tab.root.iter().flat_map(DesktopNode::terminal_ids) {
                    locations
                        .entry(id)
                        .or_insert_with(|| (space.id.clone(), tab.id.clone()));
                }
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
            let terminal = *live.get(runtime.core_reference()?)?;
            (!terminal.reference.address.contains('/')).then_some(terminal)
        };
        let mut placements = Vec::new();
        for workspace in &self.state.workspaces {
            let tabs: Vec<_> = workspace
                .tabs
                .iter()
                .map(|tab| {
                    let records: Vec<_> = tab
                        .layout
                        .pane_ids()
                        .into_iter()
                        .filter_map(|pane| Some((pane, lookup(tab, pane)?)))
                        .collect();
                    (tab, records)
                })
                .collect();
            let Some((_, first_terminal)) = tabs.iter().find_map(|(_, records)| records.first())
            else {
                continue;
            };
            let matching_workspace =
                tabs.iter()
                    .flat_map(|(_, records)| records)
                    .find_map(|(_, core)| {
                        locations
                            .get(core.reference.address.as_str())
                            .map(|(space, _)| space)
                    });
            let fallback_space = matching_workspace
                .cloned()
                .unwrap_or_else(|| desktop_id("sp", first_terminal));
            for (tab, records) in tabs {
                let matching_tab = records
                    .iter()
                    .find_map(|(_, core)| locations.get(core.reference.address.as_str()));
                let Some((_, first_terminal)) = records.first() else {
                    continue;
                };
                let (space_id, tab_id) = matching_tab
                    .cloned()
                    .unwrap_or_else(|| (fallback_space.clone(), desktop_id("tb", first_terminal)));
                let addresses: HashMap<_, _> = records
                    .iter()
                    .map(|(pane, core)| (*pane, core.reference.address.as_str()))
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
        document: &desktop::DesktopDocument,
        terminals: &[CoreTerminal],
        attached: &HashMap<crate::core::CoreTerminalRef, TerminalId>,
        pending: &mut Pending<'_>,
    ) {
        for space in &document.spaces {
            let existing_ids: HashSet<_> = terminals
                .iter()
                .filter(|core| {
                    desktop::membership_from_labels(&core.labels)
                        .is_some_and(|membership| membership.space_id == space.id)
                        || space
                            .tabs
                            .iter()
                            .filter_map(|tab| tab.root.as_ref())
                            .any(|root| {
                                root.terminal_ids()
                                    .contains(&core.reference.address.as_str())
                            })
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
                    self.attach_desktop_node(node, pending, &mut panes, &mut reused)
                });
                // Labels can arrive before Desktop records its new tree leaf.
                let absent = terminals.iter().filter(|core| {
                    desktop::membership_from_labels(&core.labels).is_some_and(|membership| {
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
        pending: &mut Pending<'_>,
        panes: &mut Vec<(PaneId, PaneState)>,
        reused: &mut HashMap<String, PaneId>,
    ) -> Option<Node> {
        match &node.kind {
            DesktopNodeKind::Terminal { terminal_id } => {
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
                        self.attach_desktop_node(child, pending, panes, reused)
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
        let core = *pending.get(address)?;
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
        pending.remove(address);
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
