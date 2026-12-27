//! Core owns the processes and their status. The TUI maintains a projection for
//! its workspace, tab and pane controls.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::events::AppEvent;

use super::{connection, CoreTerminalRef};

const TUI_OWNER_LABEL: &str = "herdr-core-tui";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct CoreTerminal {
    #[serde(flatten)]
    pub(crate) reference: CoreTerminalRef,
    pub(crate) cwd: PathBuf,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) labels: serde_json::Map<String, Value>,
    #[serde(default)]
    pub(crate) status: Option<Status>,
    #[serde(default)]
    foreground: Option<Foreground>,
}

impl CoreTerminal {
    pub(crate) fn needs_desktop_placement(&self) -> bool {
        self.labels.get(TUI_OWNER_LABEL).and_then(Value::as_str) == Some("1")
            && super::desktop::membership_from_labels(&self.labels).is_none()
    }

    pub(crate) fn current_cwd(&self) -> &Path {
        self.foreground
            .as_ref()
            .map(|process| process.cwd.as_path())
            .filter(|cwd| cwd.is_absolute())
            .unwrap_or(&self.cwd)
    }

    pub(crate) fn foreground_agent(&self) -> Option<crate::detect::Agent> {
        self.foreground.as_ref().and_then(|process| {
            crate::detect::parse_agent_label(&process.name).or_else(|| {
                process.argv.iter().take(3).find_map(|arg| {
                    let executable = Path::new(arg).file_name()?.to_str()?;
                    crate::detect::parse_agent_label(executable)
                })
            })
        })
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) app: String,
    #[serde(default)]
    pub(crate) msg: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Foreground {
    cwd: PathBuf,
    name: String,
    argv: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub(crate) terminals: Vec<CoreTerminal>,
    pub(crate) machines: Vec<super::CoreMachine>,
    pub(crate) layouts: Vec<DesktopLayout>,
    pub(crate) observed_at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DesktopLayout {
    pub(crate) machine: Option<String>,
    pub(crate) version: Option<u64>,
    pub(crate) value: Option<Value>,
}

#[derive(Deserialize)]
struct TerminalList {
    terminals: Vec<CoreTerminal>,
    #[serde(default)]
    machines: Vec<super::CoreMachine>,
}

impl Catalog {
    async fn fetch(ensure_running: bool) -> io::Result<Self> {
        let observed_at = Instant::now();
        let list = tokio::task::spawn_blocking(move || {
            if ensure_running {
                connection::ensure_running()?;
            }
            Self::list_terminals()
        })
        .await
        .map_err(io::Error::other)??;
        let terminals = list.terminals;
        let mut machines = BTreeSet::from([None]);
        machines.extend(
            terminals
                .iter()
                .filter_map(|terminal| terminal.reference.machine_and_id().0)
                .map(|machine| Some(machine.to_owned())),
        );
        let mut machines = machines.into_iter();
        let mut fetches = tokio::task::JoinSet::new();
        for machine in machines.by_ref().take(8) {
            fetches.spawn_blocking(move || DesktopLayout::fetch(machine));
        }
        let mut layouts = Vec::new();
        while let Some(result) = fetches.join_next().await {
            layouts.extend(result.ok().flatten());
            if let Some(machine) = machines.next() {
                fetches.spawn_blocking(move || DesktopLayout::fetch(machine));
            }
        }
        layouts.sort_by(|a, b| a.machine.cmp(&b.machine));
        Ok(Self {
            terminals,
            machines: list.machines,
            layouts,
            observed_at,
        })
    }

    fn list_terminals() -> io::Result<TerminalList> {
        let mut list: TerminalList =
            serde_json::from_value(connection::call("terminal.list", json!({}))?)?;
        if let Ok(caller) = std::env::var("HC_TERMINAL_ID") {
            list.terminals
                .retain(|terminal| terminal.reference.address != caller);
        }
        Ok(list)
    }
}

impl DesktopLayout {
    fn fetch(machine: Option<String>) -> Option<Self> {
        let mut params = json!({"name": super::desktop::DOCUMENT});
        if let Some(machine) = &machine {
            params["on"] = json!(machine);
        }
        // An optional remote layout must not hold up the live terminal catalog.
        let mut doc =
            connection::call_with_timeout("doc.get", params, Duration::from_secs(2)).ok()?;
        let version = doc["version"].as_u64();
        let value = doc
            .get_mut("value")
            .filter(|value| !value.is_null())
            .map(Value::take);
        Some(Self {
            machine,
            version,
            value,
        })
    }
}

static STARTUP: OnceLock<Catalog> = OnceLock::new();

pub(crate) async fn prepare() -> io::Result<&'static Catalog> {
    if let Some(catalog) = STARTUP.get() {
        return Ok(catalog);
    }
    let catalog = Catalog::fetch(true).await.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("could not connect to Herdr Core: {err}"),
        )
    })?;
    Ok(STARTUP.get_or_init(|| catalog))
}

pub(crate) fn startup_terminal(reference: &CoreTerminalRef) -> Option<&'static CoreTerminal> {
    STARTUP
        .get()?
        .terminals
        .iter()
        .find(|terminal| terminal.reference == *reference)
}

pub(crate) fn watch(events: tokio::sync::mpsc::Sender<AppEvent>) {
    tokio::spawn(async move {
        let mut reachable = true;
        let mut previous: HashSet<_> = STARTUP
            .get()
            .into_iter()
            .flat_map(|catalog| &catalog.terminals)
            .map(|terminal| terminal.reference.clone())
            .collect();
        let mut pending = HashSet::new();
        let mut interval = tokio::time::interval(Duration::from_millis(750));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = events.closed() => break,
                _ = interval.tick() => {}
            }
            let update = match Catalog::fetch(false).await {
                Ok(catalog) => {
                    reachable = true;
                    let current: HashSet<_> = catalog
                        .terminals
                        .iter()
                        .map(|terminal| terminal.reference.clone())
                        .collect();
                    pending.extend(previous.difference(&current).cloned());
                    pending.retain(|reference| !current.contains(reference));
                    previous = current;
                    Ok(catalog)
                }
                Err(err) if reachable => {
                    reachable = false;
                    Err(err.to_string())
                }
                Err(_) => continue,
            };
            if events
                .send(AppEvent::CoreCatalogUpdated(update))
                .await
                .is_err()
            {
                break;
            }
            if !pending.is_empty() {
                let candidates = pending.clone();
                match tokio::task::spawn_blocking(move || {
                    super::desktop_sync::remove_finished(&candidates)
                })
                .await
                {
                    Ok(retry) => pending = retry,
                    Err(err) => tracing::warn!(%err, "could not check finished Core terminals"),
                }
            }
        }
    });
}

pub(crate) fn run(cmd: &CommandBuilder, rows: u16, cols: u16) -> io::Result<CoreTerminal> {
    let argv = cmd
        .get_argv()
        .iter()
        .map(|arg| {
            arg.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Core requires UTF-8 arguments")
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let cwd = cmd
        .get_cwd()
        .map(|cwd| {
            cwd.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Core requires a UTF-8 directory",
                )
            })
        })
        .transpose()?;
    let env: HashMap<_, _> = cmd.iter_extra_env_as_str().collect();
    let params = json!({
        "argv": argv,
        "cwd": cwd,
        "env": env,
        "keep": cmd.is_default_prog(),
        "no_parent": true,
        "no_notify": true,
        "labels": { (TUI_OWNER_LABEL): "1" },
        "size": {"rows": rows, "cols": cols},
    });
    Ok(serde_json::from_value(connection::call(
        "terminal.run",
        params,
    )?)?)
}

pub(crate) fn run_remote_shell(
    machine: &str,
    cwd: &Path,
    extra_env: &[(String, String)],
    rows: u16,
    cols: u16,
) -> io::Result<CoreTerminal> {
    let cwd = cwd.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Core requires a UTF-8 directory",
        )
    })?;
    let env: HashMap<_, _> = extra_env.iter().map(|(key, value)| (key, value)).collect();
    let mut terminal: CoreTerminal = serde_json::from_value(connection::call(
        "terminal.run",
        json!({
            "on": machine, "argv": [], "cwd": cwd, "env": env,
            "keep": true, "no_parent": true, "no_notify": true,
            "labels": { (TUI_OWNER_LABEL): "1" },
            "size": {"rows": rows, "cols": cols},
        }),
    )?)?;
    if terminal.reference.machine_and_id().0.is_none() {
        terminal.reference.address = format!("{machine}/{}", terminal.reference.address);
    }
    Ok(terminal)
}

pub(crate) fn kill(reference: &CoreTerminalRef) -> io::Result<()> {
    if !is_live(reference)? {
        return Ok(());
    }
    connection::call("terminal.kill", json!({"terminal": reference.address})).map(|_| ())
}

pub(crate) fn is_live(reference: &CoreTerminalRef) -> io::Result<bool> {
    let terminal = connection::call("terminal.get", json!({"terminal": reference.address}))?;
    Ok(
        terminal["created_ms"].as_u64() == Some(reference.created_ms)
            && terminal["state"].as_str() == Some("live"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_list_keeps_machines_without_terminals_and_accepts_older_cores() {
        let list: TerminalList = serde_json::from_value(json!({
            "terminals": [],
            "machines": [
                {"name": "empty", "state": "connected", "target": "user@host"},
                {"name": "away", "state": "unreachable"}
            ]
        }))
        .unwrap();
        assert_eq!(list.machines.len(), 2);
        assert_eq!(list.machines[0].name, "empty");
        assert_eq!(list.machines[1].state, "unreachable");
        let old: TerminalList = serde_json::from_value(json!({"terminals": []})).unwrap();
        assert!(old.machines.is_empty());
    }
}
