//! Core owns the processes and their status. The TUI maintains a projection for
//! its workspace, tab and pane controls.

use std::collections::HashMap;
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
            && !self.reference.address.contains('/')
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
    pub(crate) desktop: Option<Value>,
    pub(crate) desktop_version: Option<u64>,
    pub(crate) observed_at: Instant,
}

impl Catalog {
    fn fetch() -> io::Result<Self> {
        let observed_at = Instant::now();
        #[derive(Deserialize)]
        struct TerminalList {
            terminals: Vec<CoreTerminal>,
        }
        let TerminalList { mut terminals } =
            serde_json::from_value(connection::call("terminal.list", json!({}))?)?;
        if let Ok(caller) = std::env::var("HC_TERMINAL_ID") {
            terminals.retain(|terminal| terminal.reference.address != caller);
        }
        let mut doc = connection::call("doc.get", json!({"name": "herdr-app"})).ok();
        let desktop_version = doc.as_ref().and_then(|doc| doc["version"].as_u64());
        let desktop = doc
            .as_mut()
            .and_then(|doc| doc.get_mut("value"))
            .filter(|value| !value.is_null())
            .map(Value::take);
        Ok(Self {
            terminals,
            desktop,
            desktop_version,
            observed_at,
        })
    }
}

static STARTUP: OnceLock<Catalog> = OnceLock::new();

pub(crate) fn prepare() -> io::Result<&'static Catalog> {
    if let Some(catalog) = STARTUP.get() {
        return Ok(catalog);
    }
    let catalog = connection::ensure_running()
        .and_then(|()| Catalog::fetch())
        .map_err(|err| {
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
        let mut interval = tokio::time::interval(Duration::from_millis(750));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = events.closed() => break,
                _ = interval.tick() => {}
            }
            let update = match tokio::task::spawn_blocking(Catalog::fetch).await {
                Ok(Ok(catalog)) => {
                    reachable = true;
                    Ok(catalog)
                }
                Ok(Err(err)) if reachable => {
                    reachable = false;
                    Err(err.to_string())
                }
                Ok(Err(_)) => continue,
                Err(err) => {
                    tracing::warn!(%err, "Core catalog task failed");
                    break;
                }
            };
            if events
                .send(AppEvent::CoreCatalogUpdated(update))
                .await
                .is_err()
            {
                break;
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
