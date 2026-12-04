//! Render a Core terminal with the same Ghostty pane renderer used for a PTY.
//! Core answers terminal queries and owns the child. This runtime only owns its
//! attachment, so dropping the TUI leaves the program running.

use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
use std::time::{Duration, Instant};

use crate::core::catalog::CoreTerminal;
use crate::core::connection::{self, AttachEvent, AttachOptions, AttachWriter};
use crate::core::CoreTerminalRef;
use crate::terminal_theme::{HostAppearance, TerminalTheme};

use super::*;

type InputResult = std::sync::mpsc::Sender<io::Result<()>>;

enum Command {
    Input(AttachWriter, Bytes),
    Resize {
        writer: AttachWriter,
        cols: u16,
        rows: u16,
        responses: Vec<Bytes>,
    },
    Focus(AttachWriter, bool),
    Display(AttachWriter, serde_json::Value),
    Automatic(AttachWriter, Bytes),
    Submit {
        writer: AttachWriter,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
        reply: InputResult,
    },
}

#[derive(Default)]
struct Attached {
    writer: Mutex<Option<AttachWriter>>,
    desired_size: Mutex<(u16, u16)>,
    display: Mutex<serde_json::Value>,
    closed: AtomicBool,
}

pub(super) struct CorePaneIo {
    pub(super) reference: CoreTerminalRef,
    attached_at: Instant,
    attached: Arc<Attached>,
    commands: mpsc::Sender<Command>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl CorePaneIo {
    fn start(
        reference: CoreTerminalRef,
        options: AttachOptions,
        display: serde_json::Value,
        mut on_event: impl FnMut(AttachEvent, &AttachWriter) + Send + 'static,
        mut on_replay: impl FnMut(u16, u16) + Send + 'static,
    ) -> io::Result<Self> {
        let attached = Arc::new(Attached {
            desired_size: Mutex::new((options.cols, options.rows)),
            display: Mutex::new(display),
            ..Attached::default()
        });
        let (commands, mut receiver) = mpsc::channel(128);
        let reader_state = attached.clone();
        let reader_reference = reference.clone();
        crate::thread_spawn::spawn_named("herdr-core-pane-reader", move || {
            let mut backoff = Duration::from_millis(150);
            while !reader_state.closed.load(Acquire) {
                let mut options = options.clone();
                (options.cols, options.rows) = *reader_state.desired_size.lock().unwrap();
                let opening_size = (options.cols, options.rows);
                match connection::attach(options) {
                    Ok(stream) => {
                        let terminal = stream.terminal();
                        if terminal["created_ms"].as_u64() != Some(reader_reference.created_ms) {
                            tracing::warn!(terminal = %reader_reference.address, "Core terminal identity changed");
                            break;
                        }
                        let actual_size =
                            |key| terminal[key].as_u64().and_then(|n| u16::try_from(n).ok());
                        let (cols, rows) = *reader_state.desired_size.lock().unwrap();
                        on_replay(
                            actual_size("cols").unwrap_or(cols),
                            actual_size("rows").unwrap_or(rows),
                        );
                        let writer = stream.writer();
                        {
                            let mut active = reader_state.writer.lock().unwrap();
                            if reader_state.closed.load(Acquire) {
                                let _ = writer.disconnect();
                                break;
                            }
                            *active = Some(writer.clone());
                        }
                        let display = reader_state.display.lock().unwrap().clone();
                        let _ = writer.display_facts(&display);
                        let (cols, rows) = *reader_state.desired_size.lock().unwrap();
                        if (cols, rows) != opening_size {
                            let _ = writer.resize(cols, rows);
                        }
                        loop {
                            match stream.recv() {
                                Ok(AttachEvent::Closed(reason)) => {
                                    tracing::debug!(?reason, terminal = %reader_reference.address, "Core closed pane stream");
                                    break;
                                }
                                Ok(event) => {
                                    backoff = Duration::from_millis(150);
                                    on_event(event, &writer);
                                }
                                Err(err) => {
                                    tracing::debug!(%err, "Core pane stream disconnected");
                                    break;
                                }
                            }
                        }
                        reader_state.writer.lock().unwrap().take();
                    }
                    Err(err) => tracing::debug!(%err, "could not attach Core pane"),
                }
                std::thread::park_timeout(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        })?;
        let writer_state = attached.clone();
        let writer_task = tokio::task::spawn_blocking(move || {
            while let Some(command) = receiver.blocking_recv() {
                if writer_state.closed.load(Acquire) {
                    break;
                }
                match command {
                    Command::Input(writer, bytes) => {
                        let _ = writer.send_input(&bytes);
                    }
                    Command::Resize {
                        writer,
                        cols,
                        rows,
                        responses,
                    } => {
                        let _ = writer.resize(cols, rows);
                        for response in responses {
                            let _ = writer.send_automatic_input(&response);
                        }
                    }
                    Command::Focus(writer, focused) => {
                        let _ = writer.focus(focused);
                    }
                    Command::Display(writer, facts) => {
                        let _ = writer.display_facts(&facts);
                    }
                    Command::Automatic(writer, bytes) => {
                        let _ = writer.send_automatic_input(&bytes);
                    }
                    Command::Submit {
                        writer,
                        text,
                        enter,
                        delay,
                        deadline,
                        reply,
                    } => {
                        let result = (|| {
                            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "Core input expired",
                                ));
                            }
                            writer.send_input(&text)?;
                            std::thread::sleep(delay);
                            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "Core submit expired",
                                ));
                            }
                            writer.send_input(&enter)
                        })();
                        let _ = reply.send(result);
                    }
                }
            }
        });
        Ok(Self {
            reference,
            attached_at: Instant::now(),
            attached,
            commands,
            writer_task,
        })
    }

    pub(super) fn shutdown(&self) {
        self.attached.closed.store(true, Release);
        if let Some(writer) = self.attached.writer.lock().unwrap().take() {
            let _ = writer.disconnect();
        }
        self.writer_task.abort();
    }

    pub(super) fn try_send_bytes(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        let Some(writer) = self.writer() else {
            return Err(mpsc::error::TrySendError::Closed(bytes));
        };
        self.commands
            .try_send(Command::Input(writer, bytes))
            .map_err(|err| match err {
                mpsc::error::TrySendError::Full(Command::Input(_, bytes)) => {
                    mpsc::error::TrySendError::Full(bytes)
                }
                mpsc::error::TrySendError::Closed(Command::Input(_, bytes)) => {
                    mpsc::error::TrySendError::Closed(bytes)
                }
                _ => unreachable!("input command was returned"),
            })
    }

    fn writer(&self) -> Option<AttachWriter> {
        self.attached.writer.lock().unwrap().clone()
    }

    pub(super) fn resize(&self, rows: u16, cols: u16, responses: Vec<Bytes>) {
        *self.attached.desired_size.lock().unwrap() = (cols, rows);
        if let Some(writer) = self.writer() {
            let _ = self.commands.try_send(Command::Resize {
                writer,
                cols,
                rows,
                responses,
            });
        }
    }

    pub(super) fn focus(&self, focused: bool) -> bool {
        self.writer().is_some_and(|writer| {
            self.commands
                .try_send(Command::Focus(writer, focused))
                .is_ok()
        })
    }

    pub(super) fn display(&self, theme: TerminalTheme) {
        let display = display_facts(theme);
        *self.attached.display.lock().unwrap() = display.clone();
        if let Some(writer) = self.writer() {
            let _ = self.commands.try_send(Command::Display(writer, display));
        }
    }

    pub(super) fn automatic_response(&self, response: impl FnOnce() -> Option<Bytes>) {
        if let (Some(writer), Some(bytes)) = (self.writer(), response()) {
            let _ = self.commands.try_send(Command::Automatic(writer, bytes));
        }
    }

    pub(super) fn queue_submission(
        &self,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<std::sync::mpsc::Receiver<io::Result<()>>> {
        let (reply, result) = std::sync::mpsc::channel();
        let writer = self.writer().ok_or_else(disconnected)?;
        self.commands
            .try_send(Command::Submit {
                writer,
                text,
                enter,
                delay,
                deadline,
                reply,
            })
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(result)
    }
}

fn display_facts(theme: TerminalTheme) -> serde_json::Value {
    let hex =
        |rgb: crate::terminal_theme::RgbColor| format!("#{:02x}{:02x}{:02x}", rgb.r, rgb.g, rgb.b);
    serde_json::json!({ "fg": theme.foreground.map(hex), "bg": theme.background.map(hex) })
}

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "Core terminal is reconnecting")
}

impl PaneRuntime {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn attach_core(
        pane_id: PaneId,
        core_terminal: &CoreTerminal,
        scrollback_limit_bytes: usize,
        host_theme: TerminalTheme,
        host_appearance: Option<HostAppearance>,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> io::Result<Self> {
        let cols = core_terminal.cols.max(MIN_PANE_COLS);
        let rows = core_terminal.rows.max(MIN_PANE_ROWS);
        let (response_tx, _response_rx) = mpsc::channel(1);
        let mut vt = crate::ghostty::Terminal::new(cols, rows, scrollback_limit_bytes)
            .map_err(|err| io::Error::other(err.to_string()))?;
        if crate::kitty_graphics::is_enabled() {
            vt.enable_kitty_graphics()
                .map_err(|err| io::Error::other(err.to_string()))?;
        }
        let ghostty = GhosttyPaneTerminal::new(vt, response_tx.clone())?;
        ghostty.apply_host_terminal_theme(host_theme);
        let _ = ghostty.apply_host_terminal_appearance(host_appearance);
        let terminal = Arc::new(PaneTerminal::new(ghostty));
        let compression = TerminalCompressionTask::spawn(pane_id, terminal.clone());
        let content_seq = Arc::new(AtomicU64::new(0));
        let content_write_lock = Arc::new(Mutex::new(()));
        let cwd = Arc::new(Mutex::new(Some(core_terminal.current_cwd().to_owned())));
        let output = {
            let terminal = terminal.clone();
            let content_seq = content_seq.clone();
            let content_write_lock = content_write_lock.clone();
            let cwd = cwd.clone();
            let wake_compression = compression.notifier();
            let runtime = tokio::runtime::Handle::current();
            move |event: AttachEvent, writer: &AttachWriter| {
                let guard = content_write_lock.lock().unwrap();
                content_seq.fetch_add(1, AcqRel);
                let result = match event {
                    AttachEvent::Output(bytes) => {
                        Some(terminal.process_pty_bytes(pane_id, 0, &bytes, &response_tx))
                    }
                    AttachEvent::Resized { cols, rows } => {
                        let _ = terminal.resize(rows, cols, 0, 0);
                        None
                    }
                    AttachEvent::Closed(_) => None,
                };
                content_seq.fetch_add(1, Release);
                drop(guard);
                wake_compression.wake();
                let Some(result) = result else {
                    if render_dirty.request_pty(pane_id) {
                        render_notify.notify_one();
                    }
                    return;
                };
                publish_terminal_bells(pane_id, result.terminal_bells, &events);
                for content in result.clipboard_writes {
                    let _ = events.try_send(AppEvent::ClipboardWrite { content });
                }
                for response in result.terminal_responses {
                    let _ = writer.send_automatic_input(&response);
                }
                if let Some(path) = result.reported_cwd {
                    publish_reported_cwd(pane_id, path, &cwd, &events);
                }
                let title =
                    result.terminal_title_changed && render_dirty.request_terminal_title(pane_id);
                let output = result.request_render && render_dirty.request_pty(pane_id);
                if title || output {
                    render_notify.notify_one();
                }
                if let Some(delay) = result.render_delay {
                    let dirty = render_dirty.clone();
                    let notify = render_notify.clone();
                    runtime.spawn(async move {
                        tokio::time::sleep(delay).await;
                        if dirty.request_pty(pane_id) {
                            notify.notify_one();
                        }
                    });
                }
            }
        };
        let options = AttachOptions {
            history: 3000,
            resumed: true,
            ..AttachOptions::new(core_terminal.reference.address.clone(), cols, rows)
        };
        let replay_terminal = terminal.clone();
        let replay_lock = content_write_lock.clone();
        let replay_seq = content_seq.clone();
        let io = CorePaneIo::start(
            core_terminal.reference.clone(),
            options,
            display_facts(host_theme),
            output,
            move |cols, rows| {
                let _guard = replay_lock.lock().unwrap();
                replay_seq.fetch_add(1, AcqRel);
                let (responses, _) = mpsc::channel(1);
                let _ = replay_terminal.process_pty_bytes(pane_id, 0, b"\x1bc", &responses);
                let _ =
                    replay_terminal.resize(rows.max(MIN_PANE_ROWS), cols.max(MIN_PANE_COLS), 0, 0);
                replay_seq.fetch_add(1, Release);
            },
        )?;
        Ok(Self {
            pane_id,
            terminal,
            io: PaneRuntimeIo::Core(io),
            current_size: Cell::new((rows, cols, 0, 0)),
            child_pid: Arc::new(AtomicU32::new(0)),
            reported_cwd: cwd,
            persistence_cwd: Mutex::new(None),
            cwd_process_exited: Arc::new(AtomicBool::new(false)),
            child_wait_completed: None,
            kitty_keyboard_flags: Arc::new(AtomicU16::new(0)),
            content_seq,
            content_write_lock,
            detection_content_seq: Arc::new(AtomicU64::new(0)),
            full_lifecycle_authority_active: Arc::new(AtomicBool::new(false)),
            self_reported_agent_active: Arc::new(AtomicBool::new(false)),
            detect_reset_notify: Arc::new(Notify::new()),
            pending_release: Arc::new(Mutex::new(None)),
            preserve_processes_on_drop: true,
            compression,
            detect_handle: None,
        })
    }

    pub(crate) fn core_reference(&self) -> Option<&CoreTerminalRef> {
        match &self.io {
            PaneRuntimeIo::Core(io) => Some(&io.reference),
            _ => None,
        }
    }

    pub(crate) fn core_attached_at(&self) -> Option<Instant> {
        match &self.io {
            PaneRuntimeIo::Core(io) => Some(io.attached_at),
            _ => None,
        }
    }

    pub(crate) fn update_core_cwd(&self, cwd: &Path) {
        if matches!(&self.io, PaneRuntimeIo::Core(_)) {
            if let Ok(mut reported) = self.reported_cwd.lock() {
                *reported = Some(cwd.to_owned());
            }
        }
    }
}
