//! Backend selection and Herdr Core client support.

use std::io;

#[cfg(unix)]
pub(crate) mod catalog;
#[cfg(unix)]
pub(crate) mod connection;
#[cfg(unix)]
pub(crate) mod desktop;
#[cfg(unix)]
pub(crate) mod desktop_sync;

/// Remote profiles reported by Core, including machines without live terminals.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub(crate) struct CoreMachine {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) workspace_ids: Vec<String>,
}

const MODE_ENV: &str = "HERDR_CORE_TUI";
pub(crate) const BINARY_NAME: &str = "hc-tui";

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq, Hash)]
pub(crate) struct CoreTerminalRef {
    pub(crate) address: String,
    pub(crate) created_ms: u64,
}

impl CoreTerminalRef {
    pub(crate) fn machine_and_id(&self) -> (Option<&str>, &str) {
        self.address
            .split_once('/')
            .map_or((None, self.address.as_str()), |(machine, id)| {
                (Some(machine), id)
            })
    }
}

pub(crate) fn enabled() -> bool {
    cfg!(unix) && std::env::var_os(MODE_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

/// Select the backend before resolving any of Herdr's sockets or session paths.
pub(crate) fn configure(args: &mut Vec<String>) -> io::Result<()> {
    let named_port = args
        .first()
        .and_then(|program| std::path::Path::new(program).file_name())
        .is_some_and(|name| name == BINARY_NAME || name == "herdrc" || name == "herdr-core-tui");
    let flag = args.get(1).is_some_and(|arg| arg == "--core");
    if !named_port && !flag && !enabled() {
        return Ok(());
    }
    if !cfg!(unix) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Herdr Core mode requires macOS or Linux",
        ));
    }
    if flag {
        args.remove(1);
    }
    // The private TUI coordinator inherits this when it daemonizes.
    std::env::set_var(MODE_ENV, "1");
    Ok(())
}

pub(crate) fn state_dir(config_dir: &std::path::Path, session: Option<&str>) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};

    let hc_session = std::env::var_os("HC_SESSION");
    let hc_socket = std::env::var_os("HC_SOCKET");
    if let (None, None, None) = (&hc_session, &hc_socket, session) {
        return config_dir.join("core");
    }

    // Keep Unix socket paths short while distinguishing independent Core targets.
    let mut digest = Sha256::new();
    for field in [
        hc_session.as_deref(),
        hc_socket.as_deref(),
        session.map(AsRef::as_ref),
    ] {
        if let Some(field) = field {
            let bytes = field.as_encoded_bytes();
            digest.update(bytes.len().to_le_bytes());
            digest.update(bytes);
        } else {
            digest.update(0usize.to_le_bytes());
        }
    }
    let key = digest.finalize();
    config_dir.join(format!(
        "core-{:02x}{:02x}{:02x}{:02x}{:02x}",
        key[0], key[1], key[2], key[3], key[4]
    ))
}
