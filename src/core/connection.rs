//! Native herdr-core framed API transport.
//!
//! Core owns terminal query replies. This module forwards user input and the
//! terminal byte stream without trying to interpret either one.

use serde_json::{json, Value};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const GENERATION: u32 = 1;
const HEADER_LEN: usize = 9;
const MAX_FRAME: usize = 16 * 1024 * 1024;
const DATA: u8 = 0;
const CREDIT: u8 = 1;
const CLOSE: u8 = 2;
const RESIZE: u8 = 3;
const FOCUS: u8 = 4;
const FACTS: u8 = 5;
const AUTOMATIC_INPUT: u8 = 6;

/// A single JSON-RPC call on the current Herdr Core session.
pub fn call(method: &str, params: Value) -> io::Result<Value> {
    call_with_timeout(method, params, Duration::from_secs(15))
}

pub(crate) fn call_with_timeout(
    method: &str,
    params: Value,
    timeout: Duration,
) -> io::Result<Value> {
    let stream = connect()?;
    handshake(&stream)?;
    stream.set_read_timeout(Some(timeout))?;
    exchange(&stream, method, params)
}

fn exchange(stream: &UnixStream, method: &str, params: Value) -> io::Result<Value> {
    let id = 1;
    send_json(stream, id, method, params)?;
    let mut reader = stream;
    loop {
        let Some((channel, kind, payload)) = read_frame(&mut reader)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Herdr Core closed during RPC",
            ));
        };
        if channel != 0 || kind != DATA {
            continue;
        }
        for line in payload
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
        {
            let reply: Value = serde_json::from_slice(line).map_err(invalid_data)?;
            if reply["id"] == id {
                return rpc_result(reply);
            }
        }
    }
}

/// Parameters for opening a per-terminal stream.
#[derive(Clone, Debug)]
pub struct AttachOptions {
    pub terminal: String,
    pub cols: u16,
    pub rows: u16,
    pub history: usize,
    pub observe: bool,
    /// Set when reconnecting an existing pane after its previous stream ended.
    pub resumed: bool,
}

impl AttachOptions {
    pub fn new(terminal: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            terminal: terminal.into(),
            cols,
            rows,
            history: 0,
            observe: false,
            resumed: false,
        }
    }
}

/// Events produced by a terminal stream. The first `Output` is Core's full
/// first paint, followed by terminal output bytes.
#[derive(Debug)]
pub enum AttachEvent {
    Output(Vec<u8>),
    Resized { cols: u16, rows: u16 },
    Closed(Option<Value>),
}

/// A cloneable writer for user input and viewport changes on an attach stream.
#[derive(Clone)]
pub struct AttachWriter {
    stream: Arc<Mutex<UnixStream>>,
    shutdown: Arc<UnixStream>,
    channel: u32,
    automatic_input: bool,
}

impl AttachWriter {
    /// Send user bytes verbatim. Do not use this for emulator-generated replies;
    /// Core already handles terminal queries on the program's behalf.
    pub fn send_input(&self, bytes: &[u8]) -> io::Result<()> {
        self.send_frame(DATA, bytes)
    }

    /// Forward terminal-generated reply bytes separately from user activity.
    /// Core's viewer gate filters replies it has already handled.
    pub fn send_automatic_input(&self, bytes: &[u8]) -> io::Result<()> {
        self.send_frame(
            if self.automatic_input {
                AUTOMATIC_INPUT
            } else {
                DATA
            },
            bytes,
        )
    }

    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let mut payload = [0; 4];
        payload[..2].copy_from_slice(&cols.to_le_bytes());
        payload[2..].copy_from_slice(&rows.to_le_bytes());
        self.send_frame(RESIZE, &payload)
    }

    pub fn focus(&self, focused: bool) -> io::Result<()> {
        self.send_frame(FOCUS, &[u8::from(focused)])
    }

    pub fn display_facts(&self, facts: &Value) -> io::Result<()> {
        self.send_frame(FACTS, &serde_json::to_vec(facts)?)
    }

    /// Close both halves so a blocked reader wakes immediately.
    pub fn disconnect(&self) -> io::Result<()> {
        self.shutdown.shutdown(std::net::Shutdown::Both)
    }

    fn send_frame(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let mut stream = self.stream.lock().unwrap_or_else(|p| p.into_inner());
        write_frame(&mut *stream, self.channel, kind, payload)
    }
}

/// A terminal attach stream with a blocking output receiver and independent writer.
pub struct AttachStream {
    channel: u32,
    terminal: Value,
    reader: Mutex<UnixStream>,
    writer: AttachWriter,
}

impl AttachStream {
    pub fn terminal(&self) -> &Value {
        &self.terminal
    }

    pub fn writer(&self) -> AttachWriter {
        self.writer.clone()
    }

    /// Receive the initial replay or the next streamed update. CREDIT is returned
    /// only as the consumer drains output, preserving Core's backpressure.
    pub fn recv(&self) -> io::Result<AttachEvent> {
        let mut reader = self.reader.lock().unwrap_or_else(|p| p.into_inner());
        let event = loop {
            let Some((channel, kind, payload)) = read_frame(&mut *reader)? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Herdr Core attach stream ended",
                ));
            };
            if channel != self.channel {
                continue;
            }
            match kind {
                DATA => break AttachEvent::Output(payload),
                RESIZE if payload.len() == 4 => {
                    break AttachEvent::Resized {
                        cols: u16::from_le_bytes([payload[0], payload[1]]),
                        rows: u16::from_le_bytes([payload[2], payload[3]]),
                    }
                }
                CLOSE => {
                    break AttachEvent::Closed(if payload.is_empty() {
                        None
                    } else {
                        serde_json::from_slice(&payload).ok()
                    })
                }
                _ => continue,
            }
        };
        if let AttachEvent::Output(bytes) = &event {
            let credit = u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes();
            self.writer.send_frame(CREDIT, &credit)?;
        }
        Ok(event)
    }
}

impl Drop for AttachStream {
    fn drop(&mut self) {
        let _ = self.writer.disconnect();
    }
}

/// Open a terminal stream. It is independent from the connection used by `call`.
pub fn attach(options: AttachOptions) -> io::Result<AttachStream> {
    let writer = connect()?;
    let hello = handshake(&writer)?;
    let reply = exchange(
        &writer,
        "terminal.attach",
        json!({
            "terminal": options.terminal,
            "cols": options.cols,
            "rows": options.rows,
            "history": options.history,
            "observe": options.observe,
            "resize_notifications": options.observe,
            "resumed": options.resumed,
            "caller": std::env::var("HC_TERMINAL_ID").ok(),
            "display": {"fg": null, "bg": null, "cursor": null, "cell": null}
        }),
    )?;
    writer.set_read_timeout(None)?;
    let channel = reply["channel"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| invalid_data("terminal.attach reply omitted its stream channel"))?;
    let terminal = reply
        .get("terminal")
        .filter(|terminal| terminal.is_object())
        .cloned()
        .ok_or_else(|| invalid_data("terminal.attach reply omitted its terminal record"))?;
    let shutdown = Arc::new(writer.try_clone()?);
    let reader = Mutex::new(writer.try_clone()?);
    Ok(AttachStream {
        channel,
        terminal,
        reader,
        writer: AttachWriter {
            stream: Arc::new(Mutex::new(writer)),
            shutdown,
            channel,
            automatic_input: hello["features"]
                .as_array()
                .is_some_and(|features| features.iter().any(|f| f == "automatic_input"))
                && reply["automatic_input"] == true,
        },
    })
}

fn connect() -> io::Result<UnixStream> {
    UnixStream::connect(socket_path())
}

pub(crate) fn ensure_running() -> io::Result<()> {
    let socket = socket_path();
    match UnixStream::connect(socket) {
        Ok(_) => Ok(()),
        Err(first) => {
            start_core()?;
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match UnixStream::connect(socket) {
                    Ok(_) => return Ok(()),
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(40)),
                    Err(error) => {
                        return Err(io::Error::new(
                            error.kind(),
                            format!(
                                "cannot connect to Herdr Core at {} (first attempt: {first})",
                                socket.display()
                            ),
                        ))
                    }
                }
            }
        }
    }
}

fn start_core() -> io::Result<()> {
    let mut last = None;
    for binary in ["hc", "herdr-core"] {
        match Command::new(binary)
            .args(["server", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                last = Some(io::Error::other(format!(
                    "{binary} server start exited with {status}"
                )))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => last = Some(error),
            Err(error) => return Err(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "hc executable not found")))
}

fn socket_path() -> &'static PathBuf {
    static SOCKET: OnceLock<PathBuf> = OnceLock::new();
    SOCKET.get_or_init(resolve_socket_path)
}

fn resolve_socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HC_SOCKET").filter(|p| !p.is_empty()) {
        return path.into();
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let session = std::env::var("HC_SESSION").unwrap_or_else(|_| "default".into());
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let config_path = config_home.join("herdr-core/config.toml");
    if let Ok(config) = std::fs::read_to_string(&config_path) {
        if let Ok(config) = config.parse::<toml::Value>() {
            if let Some(socket) = config.get("socket").and_then(toml::Value::as_str) {
                return PathBuf::from(socket);
            }
        }
    }
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"));
    let state = state_home.join("herdr-core").join(&session);
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let path = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
            path.is_dir().then_some(path)
        });
    runtime
        .map_or_else(|| state.clone(), |path| path.join("herdr-core"))
        .join(format!("{session}.sock"))
}

fn handshake(writer: &UnixStream) -> io::Result<Value> {
    let request = json!({"jsonrpc":"2.0","id":0,"method":"hello","params":{"generation":GENERATION,"framed":true}});
    let mut writer = writer;
    serde_json::to_writer(&mut writer, &request)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    let mut reader = writer.try_clone()?;
    reader.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut line = Vec::new();
    let mut byte = [0; 1];
    while line.len() <= MAX_FRAME {
        reader.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    let reply: Value = serde_json::from_slice(&line).map_err(invalid_data)?;
    let result = rpc_result(reply)?;
    reader.set_read_timeout(None)?;
    writer.set_write_timeout(Some(Duration::from_secs(10)))?;
    Ok(result)
}

fn send_json(writer: &UnixStream, id: u64, method: &str, params: Value) -> io::Result<()> {
    let mut payload =
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
    payload.push(b'\n');
    let mut writer = writer;
    write_frame(&mut writer, 0, DATA, &payload)
}

fn rpc_result(reply: Value) -> io::Result<Value> {
    if let Some(error) = reply.get("error") {
        return Err(io::Error::other(format!(
            "Herdr Core RPC error: {}",
            error["message"].as_str().unwrap_or("unknown error")
        )));
    }
    reply
        .get("result")
        .cloned()
        .ok_or_else(|| invalid_data("Herdr Core RPC reply has no result"))
}

fn write_frame(writer: &mut impl Write, channel: u32, kind: u8, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Herdr Core frame is too large",
        ));
    }
    writer.write_all(&channel.to_le_bytes())?;
    writer.write_all(&[kind])?;
    writer.write_all(&(payload.len() as u32).to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

fn read_frame(reader: &mut impl Read) -> io::Result<Option<(u32, u8, Vec<u8>)>> {
    let mut header = [0; HEADER_LEN];
    match reader.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let channel = u32::from_le_bytes(header[..4].try_into().unwrap());
    let kind = header[4];
    let len = u32::from_le_bytes(header[5..].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(invalid_data("Herdr Core frame exceeded 16 MiB"));
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some((channel, kind, payload)))
}

fn invalid_data(message: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Cursor};

    #[test]
    fn framed_header_round_trips_little_endian_channel_and_length() {
        let mut encoded = Vec::new();
        write_frame(&mut encoded, 0x1234_5678, RESIZE, &[80, 0, 24, 0]).unwrap();

        let mut input = Cursor::new(encoded);
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Some((0x1234_5678, RESIZE, vec![80, 0, 24, 0]))
        );
    }

    #[test]
    fn hello_reply_switches_the_connection_to_framed_rpc() {
        let (client, server) = UnixStream::pair().unwrap();
        let peer = thread::spawn(move || {
            let mut buffered = BufReader::new(server.try_clone().unwrap());
            let mut hello = String::new();
            buffered.read_line(&mut hello).unwrap();
            let hello: Value = serde_json::from_str(&hello).unwrap();
            assert_eq!(hello["method"], "hello");
            assert_eq!(hello["params"]["generation"], GENERATION);
            assert_eq!(hello["params"]["framed"], true);

            let mut server = server;
            writeln!(
                server,
                "{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{\"framed\":true}}}}"
            )
            .unwrap();
            let Some((channel, kind, payload)) = read_frame(&mut buffered).unwrap() else {
                panic!("client closed before its framed request");
            };
            assert_eq!((channel, kind), (0, DATA));
            let request: Value =
                serde_json::from_slice(payload.strip_suffix(b"\n").unwrap()).unwrap();
            assert_eq!(request["method"], "server.status");
        });

        handshake(&client).unwrap();
        send_json(&client, 1, "server.status", json!({})).unwrap();
        peer.join().unwrap();
    }

    #[test]
    fn writer_keeps_automatic_input_separate_from_user_data() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let shutdown = Arc::new(client.try_clone().unwrap());
        let writer = AttachWriter {
            stream: Arc::new(Mutex::new(client)),
            shutdown,
            channel: 7,
            automatic_input: true,
        };

        writer.send_input(b"user").unwrap();
        assert_eq!(
            read_frame(&mut server).unwrap(),
            Some((7, DATA, b"user".to_vec()))
        );
        writer.send_automatic_input(b"reply").unwrap();
        assert_eq!(
            read_frame(&mut server).unwrap(),
            Some((7, AUTOMATIC_INPUT, b"reply".to_vec()))
        );

        let (legacy_client, mut legacy_server) = UnixStream::pair().unwrap();
        let legacy_shutdown = Arc::new(legacy_client.try_clone().unwrap());
        let legacy = AttachWriter {
            stream: Arc::new(Mutex::new(legacy_client)),
            shutdown: legacy_shutdown,
            channel: 8,
            automatic_input: false,
        };
        legacy.send_automatic_input(b"legacy reply").unwrap();
        assert_eq!(
            read_frame(&mut legacy_server).unwrap(),
            Some((8, DATA, b"legacy reply".to_vec()))
        );
        legacy.disconnect().unwrap();
        assert_eq!(read_frame(&mut legacy_server).unwrap(), None);
    }
}
