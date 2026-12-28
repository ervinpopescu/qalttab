//! Pure-Rust `qtile-rs` JSON IPC client, `subscribe` event stream, and MRU tracker.
//!
//! Wire contract (no Python runtime, no `alttab_hooks.py`, no `marshal`, no `eval`,
//! no `fire_user_hook`):
//! - Socket: `$XDG_CACHE_HOME/qtile/qtilesocket.<display>` (fallback
//!   `~/.cache/qtile/qtilesocket.<display>`), mode 0600, Unix stream socket.
//! - Command request: send one UTF-8 JSON array `[selectors, name, args, kwargs, lifted]`,
//!   half-close the write side (`shutdown(Shutdown::Write)`), read `[status, result]` to EOF
//!   (`0` = success, `1` = command error, `2` = exception).
//! - Event stream (`subscribe`): send a `subscribe` request and half-close the write side;
//!   read one JSON acknowledgment line followed by one JSON object per line containing
//!   `sequence`, `event`, and optional `window_id` (`client_managed`, `client_focus`,
//!   `client_killed`, `layout_change`).
//!
//! Contract assumptions (documented because `qtile-rs` S07/S13/S14/S18 are not landed yet):
//! - Selectors follow Qtile's standard nested-pair array form (`[["window", 42]]`,
//!   `[["group", "www"]]`, or `[]` for root).
//! - `subscribe` first tries passing the 4 event names as a single list arg; if the server
//!   rejects that with status `1`, it falls back once to zero-arg `subscribe`.
//! - Both numeric and string window IDs are accepted on input; numeric IDs are serialized as
//!   JSON integers in `window` selectors.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::ipc::MAX_IPC_PAYLOAD_BYTES;
use crate::state::WindowEntry;

const CMD_TIMEOUT: Duration = Duration::from_secs(2);
const SUBSCRIBE_READ_TIMEOUT: Duration = Duration::from_millis(500);
const HEALTHY_SESSION_DURATION: Duration = Duration::from_secs(1);
const LAYOUT_SNAPSHOT_DEBOUNCE: Duration = Duration::from_millis(120);
const MAX_EVENT_LINE_BYTES: usize = 1024 * 1024;
const SUBSCRIBED_EVENTS: &[&str] = &[
    "client_managed",
    "client_focus",
    "client_killed",
    "layout_change",
];

/// Status codes returned by `qtile-rs` JSON IPC responses `[status, result]`.
pub const IPC_STATUS_OK: i64 = 0;
pub const IPC_STATUS_COMMAND_ERROR: i64 = 1;
pub const IPC_STATUS_EXCEPTION: i64 = 2;

/// Resolve the `qtile-rs` Unix socket path.
///
/// Precedence:
/// 1. Explicit `custom` path (e.g. `--qtile-socket`).
/// 2. `QTILE_SOCKET` environment variable.
/// 3. `$XDG_CACHE_HOME/qtile/qtilesocket.<display>` (fallback `~/.cache/qtile/...`),
///    using `WAYLAND_DISPLAY`, then `DISPLAY`, then an existing `qtilesocket.*` entry,
///    then platform default (`macos` on macOS, `wayland-0` on Linux).
pub fn resolve_qtile_socket_path(custom: Option<&Path>) -> PathBuf {
    if let Some(p) = custom {
        return p.to_owned();
    }
    if let Ok(env_path) = std::env::var("QTILE_SOCKET")
        && !env_path.is_empty()
    {
        return PathBuf::from(shellexpand::tilde(&env_path).into_owned());
    }

    let cache_home = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "~/.cache".into());
    let qtile_dir = PathBuf::from(shellexpand::tilde(&cache_home).into_owned()).join("qtile");

    if let Ok(display) = std::env::var("WAYLAND_DISPLAY")
        && !display.is_empty()
    {
        return qtile_dir.join(format!("qtilesocket.{display}"));
    }
    if let Ok(display) = std::env::var("DISPLAY")
        && !display.is_empty()
    {
        return qtile_dir.join(format!("qtilesocket.{display}"));
    }

    // If neither display var is set (common on macOS), prefer an existing socket if unique.
    if let Some(unique_sock) = discover_unique_qtile_socket(&qtile_dir) {
        return unique_sock;
    }

    let default_display = if cfg!(target_os = "macos") {
        "macos"
    } else {
        "wayland-0"
    };
    qtile_dir.join(format!("qtilesocket.{default_display}"))
}

fn discover_unique_qtile_socket(qtile_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(qtile_dir).ok()?;
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name_ok = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("qtilesocket."));
            if !name_ok {
                return None;
            }
            let is_socket = std::fs::metadata(&path)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false);
            is_socket.then_some(path)
        })
        .collect();
    if found.len() == 1 { found.pop() } else { None }
}

/// Encode a window ID selector value (numeric JSON integer when parseable, else string).
pub fn wid_to_json(wid: &str) -> Value {
    if let Ok(n) = wid.parse::<u64>() {
        json!(n)
    } else {
        json!(wid)
    }
}

/// Format a `qtile-rs` command payload `[selectors, name, args, kwargs, lifted]`.
pub fn encode_command(
    selectors: &[Vec<Value>],
    name: &str,
    args: &[Value],
    kwargs: &serde_json::Map<String, Value>,
    lifted: bool,
) -> anyhow::Result<Vec<u8>> {
    let payload = json!([selectors, name, args, kwargs, lifted]);
    serde_json::to_vec(&payload).context("failed to serialize qtile-rs command")
}

/// Parse a `qtile-rs` response array `[status, result]`.
pub fn parse_command_response(data: &[u8]) -> anyhow::Result<(i64, Value)> {
    let parsed: Value = serde_json::from_slice(data).with_context(|| {
        format!(
            "invalid qtile-rs JSON response ({} bytes): {}",
            data.len(),
            String::from_utf8_lossy(&data[..data.len().min(200)])
        )
    })?;
    let arr = parsed
        .as_array()
        .context("qtile-rs response is not a [status, result] array")?;
    if arr.len() != 2 {
        bail!("qtile-rs response expected 2 elements, got {}", arr.len());
    }
    let status = arr[0]
        .as_i64()
        .context("qtile-rs response status is not an integer")?;
    Ok((status, arr[1].clone()))
}

/// Synchronous JSON IPC client for `qtile-rs`.
#[derive(Debug, Clone)]
pub struct QtileRsClient {
    socket_path: PathBuf,
    timeout: Duration,
}

impl QtileRsClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            timeout: CMD_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Execute one command against `qtile-rs` and return the result value on status `0`.
    pub fn call(
        &self,
        selectors: &[Vec<Value>],
        name: &str,
        args: &[Value],
    ) -> anyhow::Result<Value> {
        let (status, result) = self.call_raw(selectors, name, args)?;
        match status {
            IPC_STATUS_OK => Ok(result),
            IPC_STATUS_COMMAND_ERROR => bail!("qtile-rs command error for {name}: {result}"),
            IPC_STATUS_EXCEPTION => bail!("qtile-rs exception for {name}: {result}"),
            other => bail!("qtile-rs unknown status {other} for {name}: {result}"),
        }
    }

    /// Execute one command and return the raw `(status, result)` pair.
    pub fn call_raw(
        &self,
        selectors: &[Vec<Value>],
        name: &str,
        args: &[Value],
    ) -> anyhow::Result<(i64, Value)> {
        let deadline = Instant::now() + self.timeout;
        let mut stream = UnixStream::connect(&self.socket_path).with_context(|| {
            format!(
                "failed to connect to qtile-rs socket {:?}",
                self.socket_path
            )
        })?;
        let remaining = remaining_until(deadline)?;
        stream.set_read_timeout(Some(remaining))?;
        stream.set_write_timeout(Some(remaining))?;

        let kwargs = serde_json::Map::new();
        let payload = encode_command(selectors, name, args, &kwargs, false)?;
        stream.write_all(&payload)?;
        stream.shutdown(Shutdown::Write)?;

        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 8192];
        loop {
            let remaining = remaining_until(deadline)?;
            // On macOS, updating SO_RCVTIMEO after the peer closed can return EINVAL
            // while buffered response bytes are still readable.
            if let Err(e) = stream.set_read_timeout(Some(remaining))
                && e.kind() != io::ErrorKind::InvalidInput
            {
                return Err(e.into());
            }
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() + n > MAX_IPC_PAYLOAD_BYTES {
                        bail!("qtile-rs response exceeded {MAX_IPC_PAYLOAD_BYTES} bytes");
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        parse_command_response(&buf)
    }

    /// Query `groups` and return a map of `group_name -> group_label`.
    pub fn fetch_group_labels(&self) -> anyhow::Result<HashMap<String, String>> {
        let val = self.call(&[], "groups", &[])?;
        Ok(parse_groups_map(&val))
    }

    /// Query `windows` and `groups` and return enriched `WindowEntry` records plus any
    /// window ID reported as currently focused.
    pub fn fetch_snapshot(&self) -> anyhow::Result<WindowSnapshot> {
        let group_labels = self.fetch_group_labels().unwrap_or_default();
        let val = self.call(&[], "windows", &[])?;
        Ok(parse_windows_snapshot(&val, &group_labels))
    }

    /// Focus the first still-live window in `candidate_wids`, switching its group onto
    /// the current screen first when known.
    pub fn focus_candidates(
        &self,
        candidate_wids: &[String],
        window_groups: &HashMap<String, String>,
    ) -> anyhow::Result<Option<String>> {
        let mut last_err = None;
        for wid in candidate_wids {
            if let Some(group) = window_groups.get(wid)
                && !group.is_empty()
                && let Err(e) = self.call(&[vec![json!("group"), json!(group)]], "toscreen", &[])
            {
                log::debug!("qtile-rs group({group}).toscreen failed: {e}");
            }

            let win_sel = vec![vec![json!("window"), wid_to_json(wid)]];
            match self.call(&win_sel, "focus", &[]) {
                Ok(_) => {
                    // Best-effort raise; not all layouts/surfaces need or implement this.
                    let _ = self.call(&win_sel, "bring_to_front", &[]);
                    return Ok(Some(wid.clone()));
                }
                Err(e) => {
                    log::debug!("qtile-rs window({wid}).focus failed, trying fallback: {e}");
                    last_err = Some(e);
                }
            }
        }
        if let Some(err) = last_err {
            Err(err)
        } else {
            Ok(None)
        }
    }

    /// Close a window by ID via `window[wid].kill()`.
    pub fn kill_window(&self, wid: &str) -> anyhow::Result<()> {
        let win_sel = vec![vec![json!("window"), wid_to_json(wid)]];
        self.call(&win_sel, "kill", &[])?;
        Ok(())
    }

    /// Open a streaming `subscribe` connection to `qtile-rs`.
    pub fn connect_subscribe(&self) -> anyhow::Result<(UnixStream, LineBuffer)> {
        let filter_arg = json!(SUBSCRIBED_EVENTS);
        match self.open_subscribe_stream(&[filter_arg]) {
            Ok(pair) => Ok(pair),
            Err(SubscribeHandshakeError::RejectedArgs(msg)) => {
                log::debug!("qtile-rs subscribe rejected event list ({msg}); retrying with []");
                self.open_subscribe_stream(&[]).map_err(|e| match e {
                    SubscribeHandshakeError::RejectedArgs(m)
                    | SubscribeHandshakeError::Other(m) => {
                        anyhow::anyhow!(m)
                    }
                })
            }
            Err(SubscribeHandshakeError::Other(msg)) => bail!("{msg}"),
        }
    }

    fn open_subscribe_stream(
        &self,
        args: &[Value],
    ) -> Result<(UnixStream, LineBuffer), SubscribeHandshakeError> {
        let deadline = Instant::now() + self.timeout;
        let mut stream = UnixStream::connect(&self.socket_path)
            .map_err(|e| SubscribeHandshakeError::Other(format!("connect failed: {e}")))?;
        let remaining =
            remaining_until(deadline).map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;
        stream
            .set_write_timeout(Some(remaining))
            .map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;

        let kwargs = serde_json::Map::new();
        let payload = encode_command(&[], "subscribe", args, &kwargs, false)
            .map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;
        stream
            .write_all(&payload)
            .map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;
        stream
            .shutdown(Shutdown::Write)
            .map_err(|e| SubscribeHandshakeError::Other(e.to_string()))?;

        let mut line_buf = LineBuffer::new(MAX_EVENT_LINE_BYTES);
        let (ack_line, hit_eof) = match line_buf.read_ack_line_until(&mut stream, deadline) {
            Ok(AckRead::Line(line)) => (line, false),
            Ok(AckRead::Eof(tail)) => (tail, true),
            Ok(AckRead::EmptyEof) => {
                return Err(SubscribeHandshakeError::Other(
                    "qtile-rs closed subscribe stream before ack".into(),
                ));
            }
            Err(e)
                if e.kind() == io::ErrorKind::TimedOut || e.kind() == io::ErrorKind::WouldBlock =>
            {
                return Err(SubscribeHandshakeError::Other(
                    "subscribe ack timed out".into(),
                ));
            }
            Err(e) => {
                return Err(SubscribeHandshakeError::Other(format!(
                    "subscribe ack read error: {e}"
                )));
            }
        };

        let ack: Value = serde_json::from_str(ack_line.trim()).map_err(|e| {
            SubscribeHandshakeError::Other(format!("invalid subscribe ack JSON: {e}"))
        })?;
        match parse_subscribe_ack(&ack) {
            Ok(()) if hit_eof => Err(SubscribeHandshakeError::Other(
                "qtile-rs closed subscribe stream after ack".into(),
            )),
            Ok(()) => {
                let _ = stream.set_read_timeout(Some(SUBSCRIBE_READ_TIMEOUT));
                Ok((stream, line_buf))
            }
            Err((IPC_STATUS_COMMAND_ERROR, msg)) if !args.is_empty() => {
                Err(SubscribeHandshakeError::RejectedArgs(msg))
            }
            Err((_status, msg)) => Err(SubscribeHandshakeError::Other(msg)),
        }
    }
}

fn remaining_until(deadline: Instant) -> io::Result<Duration> {
    let now = Instant::now();
    if now >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "qtile-rs request deadline exceeded",
        ));
    }
    Ok(deadline.saturating_duration_since(now))
}

enum SubscribeHandshakeError {
    RejectedArgs(String),
    Other(String),
}

fn parse_subscribe_ack(ack: &Value) -> Result<(), (i64, String)> {
    if let Some(arr) = ack.as_array()
        && arr.len() == 2
        && let Some(status) = arr[0].as_i64()
    {
        return if status == IPC_STATUS_OK {
            Ok(())
        } else {
            Err((status, format!("subscribe failed ({status}): {}", arr[1])))
        };
    }
    if let Some(obj) = ack.as_object() {
        if obj.get("status").and_then(Value::as_i64) == Some(IPC_STATUS_OK)
            || obj.get("ok").and_then(Value::as_bool) == Some(true)
        {
            return Ok(());
        }
        let status = obj
            .get("status")
            .and_then(Value::as_i64)
            .unwrap_or(IPC_STATUS_COMMAND_ERROR);
        return Err((status, format!("subscribe ack rejected: {ack}")));
    }
    Err((
        IPC_STATUS_COMMAND_ERROR,
        format!("unexpected subscribe ack shape: {ack}"),
    ))
}

enum AckRead {
    Line(String),
    Eof(String),
    EmptyEof,
}

/// Bounded line accumulator that preserves partial lines across read timeouts.
pub struct LineBuffer {
    buf: Vec<u8>,
    max_bytes: usize,
}

impl LineBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(1024),
            max_bytes,
        }
    }

    /// Read the subscribe handshake acknowledgment line while enforcing `deadline` across
    /// every underlying `read()` syscall. Also returns a non-newline-terminated EOF reply
    /// so JSON command errors from `qtile-rs` can trigger zero-arg `subscribe` fallback.
    fn read_ack_line_until(
        &mut self,
        stream: &mut UnixStream,
        deadline: Instant,
    ) -> io::Result<AckRead> {
        loop {
            if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.buf.drain(..=nl).collect();
                let line = String::from_utf8(line_bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(AckRead::Line(line));
            }
            if self.buf.len() >= self.max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "subscribe line exceeded max length",
                ));
            }

            let remaining = remaining_until(deadline)?;
            // On macOS, updating SO_RCVTIMEO after the peer closed can return EINVAL
            // while buffered response bytes are still readable.
            if let Err(e) = stream.set_read_timeout(Some(remaining))
                && e.kind() != io::ErrorKind::InvalidInput
            {
                return Err(e);
            }

            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(AckRead::EmptyEof);
                    }
                    let tail_bytes = std::mem::take(&mut self.buf);
                    let tail = String::from_utf8(tail_bytes)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    return Ok(AckRead::Eof(tail));
                }
                Ok(n) => {
                    if self.buf.len() + n > self.max_bytes {
                        if let Some(rel_nl) = chunk[..n].iter().position(|&b| b == b'\n')
                            && self.buf.len() + rel_nl < self.max_bytes
                        {
                            self.buf.extend_from_slice(&chunk[..n]);
                            continue;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "subscribe line exceeded max length",
                        ));
                    }
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "subscribe ack timed out",
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Return the next complete `\n`-terminated line from `reader`, preserving any
    /// partial bytes in `self.buf` if `reader.read` returns `TimedOut`/`WouldBlock`.
    /// Returns `Ok(None)` only on clean EOF with no buffered data.
    pub fn read_next_line<R: Read>(&mut self, reader: &mut R) -> io::Result<Option<String>> {
        loop {
            if let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.buf.drain(..=nl).collect();
                let line = String::from_utf8(line_bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(Some(line));
            }
            if self.buf.len() >= self.max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "subscribe line exceeded max length",
                ));
            }

            let mut chunk = [0u8; 4096];
            match reader.read(&mut chunk) {
                Ok(0) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    // Trailing non-newline-terminated line at EOF: discard incomplete tail.
                    self.buf.clear();
                    return Ok(None);
                }
                Ok(n) => {
                    if self.buf.len() + n > self.max_bytes {
                        // Allow completing the current line only if `\n` appears within max_bytes.
                        if let Some(rel_nl) = chunk[..n].iter().position(|&b| b == b'\n')
                            && self.buf.len() + rel_nl < self.max_bytes
                        {
                            self.buf.extend_from_slice(&chunk[..n]);
                            continue;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "subscribe line exceeded max length",
                        ));
                    }
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) => return Err(e),
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowSnapshot {
    pub windows: Vec<WindowEntry>,
    pub focused_wid: Option<String>,
    pub group_labels: HashMap<String, String>,
    pub sequence: Option<u64>,
}

/// Parse `groups` command result into `group_name -> label`.
pub fn parse_groups_map(val: &Value) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(obj) = val.as_object() else {
        return map;
    };
    for (name, info) in obj {
        let label = info
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_owned();
        map.insert(name.clone(), label);
    }
    map
}

/// Parse `windows` command result into a `WindowSnapshot`.
pub fn parse_windows_snapshot(
    val: &Value,
    group_labels: &HashMap<String, String>,
) -> WindowSnapshot {
    let (arr, sequence) = if let Some(arr) = val.as_array() {
        (arr, None)
    } else if let Some(obj) = val.as_object()
        && let Some(arr) = obj.get("windows").and_then(Value::as_array)
    {
        let seq = obj
            .get("sequence")
            .or_else(|| obj.get("event_sequence"))
            .and_then(Value::as_u64);
        (arr, seq)
    } else {
        return WindowSnapshot {
            windows: Vec::new(),
            focused_wid: None,
            group_labels: group_labels.clone(),
            sequence: None,
        };
    };

    let mut windows = Vec::with_capacity(arr.len());
    let mut focused_wid = None;
    for item in arr {
        if let Some((entry, is_focused)) = parse_window_object(item, group_labels) {
            if is_focused && focused_wid.is_none() {
                focused_wid = Some(entry.id.clone());
            }
            windows.push(entry);
        }
    }

    WindowSnapshot {
        windows,
        focused_wid,
        group_labels: group_labels.clone(),
        sequence,
    }
}

fn value_to_wid(val: &Value) -> Option<String> {
    if let Some(n) = val.as_u64() {
        Some(n.to_string())
    } else if let Some(n) = val.as_i64() {
        (n >= 0).then(|| n.to_string())
    } else {
        val.as_str()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }
}

fn extract_wm_class(obj: &serde_json::Map<String, Value>) -> String {
    if let Some(val) = obj.get("wm_class").or_else(|| obj.get("class")) {
        if let Some(s) = val.as_str() {
            return s.to_owned();
        }
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.is_empty()
                {
                    return s.to_owned();
                }
            }
        }
    }
    String::new()
}

fn parse_window_object(
    item: &Value,
    group_labels: &HashMap<String, String>,
) -> Option<(WindowEntry, bool)> {
    let obj = item.as_object()?;
    let id = obj
        .get("id")
        .or_else(|| obj.get("window_id"))
        .and_then(value_to_wid)?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let class = extract_wm_class(obj);
    let group_name = obj
        .get("group")
        .or_else(|| obj.get("group_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let group_label = obj
        .get("group_label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| group_labels.get(&group_name).cloned())
        .unwrap_or_default();
    let focused = obj.get("focused").and_then(Value::as_bool).unwrap_or(false);

    Some((
        WindowEntry {
            id,
            name,
            class,
            group_name,
            group_label,
        },
        focused,
    ))
}

/// Parsed event delivered over a `qtile-rs` `subscribe` NDJSON stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QtileRsEvent {
    pub sequence: u64,
    pub kind: QtileRsEventKind,
    pub window_id: Option<String>,
    pub inline_window: Option<WindowEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QtileRsEventKind {
    ClientManaged,
    ClientFocus,
    ClientKilled,
    LayoutChange,
    Other,
}

pub fn parse_subscribe_event(line: &str) -> anyhow::Result<QtileRsEvent> {
    let val: Value = serde_json::from_str(line.trim()).context("invalid subscribe event JSON")?;
    let obj = val
        .as_object()
        .context("subscribe event is not a JSON object")?;
    let sequence = obj.get("sequence").and_then(Value::as_u64).unwrap_or(0);
    let event_name = obj
        .get("event")
        .and_then(Value::as_str)
        .context("subscribe event missing string `event` field")?;
    let kind = match event_name {
        "client_managed" => QtileRsEventKind::ClientManaged,
        "client_focus" => QtileRsEventKind::ClientFocus,
        "client_killed" => QtileRsEventKind::ClientKilled,
        "layout_change" => QtileRsEventKind::LayoutChange,
        _ => QtileRsEventKind::Other,
    };
    let window_id = obj
        .get("window_id")
        .or_else(|| obj.get("id"))
        .and_then(value_to_wid);

    // Optional inline window metadata if the server includes it alongside window_id.
    let inline_window = if window_id.is_some()
        && (obj.contains_key("name")
            || obj.contains_key("wm_class")
            || obj.contains_key("class")
            || obj.contains_key("group")
            || obj.contains_key("group_name"))
    {
        parse_window_object(&val, &HashMap::new()).map(|(w, _)| w)
    } else {
        None
    };

    Ok(QtileRsEvent {
        sequence,
        kind,
        window_id,
        inline_window,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MruEventEffect {
    Unchanged,
    Changed,
    NeedsSnapshot,
}

/// Pure, deterministic MRU tracker fed by `qtile-rs` snapshots and `subscribe` events.
#[derive(Debug, Default, Clone)]
pub struct MruTracker {
    order: Vec<WindowEntry>,
    group_labels: HashMap<String, String>,
    last_sequence: u64,
}

impl MruTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn windows(&self) -> &[WindowEntry] {
        &self.order
    }

    pub fn group_for_wid(&self, wid: &str) -> Option<&str> {
        self.order
            .iter()
            .find(|w| w.id == wid)
            .map(|w| w.group_name.as_str())
    }

    pub fn window_groups_map(&self) -> HashMap<String, String> {
        self.order
            .iter()
            .filter(|w| !w.group_name.is_empty())
            .map(|w| (w.id.clone(), w.group_name.clone()))
            .collect()
    }

    pub fn reset_sequence(&mut self) {
        self.last_sequence = 0;
    }

    pub fn advance_sequence(&mut self, seq: u64) {
        if seq > self.last_sequence {
            self.last_sequence = seq;
        }
    }

    /// Reconcile a full `windows` + `groups` snapshot while preserving prior MRU ordering
    /// for surviving windows.
    pub fn apply_snapshot(&mut self, snapshot: WindowSnapshot) {
        if let Some(seq) = snapshot.sequence {
            self.advance_sequence(seq);
        }
        self.group_labels = snapshot.group_labels;
        let fresh_by_id: HashMap<String, WindowEntry> = snapshot
            .windows
            .iter()
            .cloned()
            .map(|w| (w.id.clone(), w))
            .collect();

        let mut next = Vec::with_capacity(snapshot.windows.len());
        let mut seen = HashSet::with_capacity(snapshot.windows.len());

        // Keep prior MRU order for surviving windows with refreshed metadata.
        for old in &self.order {
            if let Some(fresh) = fresh_by_id.get(&old.id) {
                next.push(fresh.clone());
                seen.insert(old.id.clone());
            }
        }
        // Append newly discovered windows.
        for fresh in snapshot.windows {
            if !seen.contains(&fresh.id) {
                next.push(fresh);
            }
        }
        // Ensure the currently focused window is at MRU index 0.
        if let Some(focused) = snapshot.focused_wid
            && let Some(pos) = next.iter().position(|w| w.id == focused)
            && pos > 0
        {
            let win = next.remove(pos);
            next.insert(0, win);
        }

        self.order = next;
    }

    /// Apply a streamed `subscribe` event. Returns whether the list changed or needs a
    /// snapshot refresh to populate metadata.
    pub fn apply_event(&mut self, ev: &QtileRsEvent) -> MruEventEffect {
        self.apply_event_tracked(ev).0
    }

    fn apply_event_tracked(&mut self, ev: &QtileRsEvent) -> (MruEventEffect, bool) {
        if ev.sequence != 0 {
            if ev.sequence <= self.last_sequence {
                return (MruEventEffect::Unchanged, false);
            }
            self.last_sequence = ev.sequence;
        }

        match ev.kind {
            QtileRsEventKind::ClientFocus => {
                let Some(ref wid) = ev.window_id else {
                    return (MruEventEffect::NeedsSnapshot, false);
                };
                if let Some(pos) = self.order.iter().position(|w| w.id == *wid) {
                    let mut entry = self.order.remove(pos);
                    if let Some(ref inline) = ev.inline_window {
                        merge_window_metadata(&mut entry, inline, &self.group_labels);
                    }
                    self.order.insert(0, entry);
                    (MruEventEffect::Changed, true)
                } else if let Some(ref inline) = ev.inline_window {
                    let mut entry = inline.clone();
                    fill_group_label(&mut entry, &self.group_labels);
                    self.order.insert(0, entry);
                    (MruEventEffect::NeedsSnapshot, true)
                } else {
                    (MruEventEffect::NeedsSnapshot, false)
                }
            }
            QtileRsEventKind::ClientManaged => {
                let Some(ref wid) = ev.window_id else {
                    return (MruEventEffect::NeedsSnapshot, false);
                };
                if let Some(existing) = self.order.iter_mut().find(|w| w.id == *wid) {
                    if let Some(ref inline) = ev.inline_window {
                        merge_window_metadata(existing, inline, &self.group_labels);
                        return (MruEventEffect::Changed, true);
                    }
                    return (MruEventEffect::NeedsSnapshot, false);
                }
                if let Some(ref inline) = ev.inline_window {
                    let mut entry = inline.clone();
                    fill_group_label(&mut entry, &self.group_labels);
                    self.order.push(entry);
                    (MruEventEffect::Changed, true)
                } else {
                    (MruEventEffect::NeedsSnapshot, false)
                }
            }
            QtileRsEventKind::ClientKilled => {
                let Some(ref wid) = ev.window_id else {
                    return (MruEventEffect::NeedsSnapshot, false);
                };
                let before = self.order.len();
                self.order.retain(|w| w.id != *wid);
                if self.order.len() != before {
                    (MruEventEffect::Changed, true)
                } else {
                    (MruEventEffect::Unchanged, false)
                }
            }
            QtileRsEventKind::LayoutChange => (MruEventEffect::NeedsSnapshot, false),
            QtileRsEventKind::Other => (MruEventEffect::Unchanged, false),
        }
    }
}

fn fill_group_label(entry: &mut WindowEntry, group_labels: &HashMap<String, String>) {
    if entry.group_label.is_empty()
        && let Some(label) = group_labels.get(&entry.group_name)
    {
        entry.group_label = label.clone();
    }
}

fn merge_window_metadata(
    dst: &mut WindowEntry,
    src: &WindowEntry,
    group_labels: &HashMap<String, String>,
) {
    if !src.name.is_empty() {
        dst.name = src.name.clone();
    }
    if !src.class.is_empty() {
        dst.class = src.class.clone();
    }
    let group_changed = !src.group_name.is_empty() && src.group_name != dst.group_name;
    if group_changed {
        dst.group_name = src.group_name.clone();
    }
    if !src.group_label.is_empty() {
        dst.group_label = src.group_label.clone();
    } else if group_changed {
        dst.group_label = group_labels
            .get(&dst.group_name)
            .cloned()
            .unwrap_or_default();
    } else {
        fill_group_label(dst, group_labels);
    }
}

/// Shared live MRU state updated by the background `qtile-rs` subscriber thread.
#[derive(Debug, Default)]
pub struct SharedMruState {
    inner: RwLock<(u64, MruTracker)>,
}

impl SharedMruState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn windows(&self) -> Vec<WindowEntry> {
        self.inner
            .read()
            .expect("mru lock poisoned")
            .1
            .windows()
            .to_vec()
    }

    /// Return `(revision, windows)` atomically so callers can reject stale queued updates.
    pub fn snapshot(&self) -> (u64, Vec<WindowEntry>) {
        let guard = self.inner.read().expect("mru lock poisoned");
        (guard.0, guard.1.windows().to_vec())
    }

    pub fn window_groups(&self) -> HashMap<String, String> {
        self.inner
            .read()
            .expect("mru lock poisoned")
            .1
            .window_groups_map()
    }

    pub fn apply_snapshot(&self, snapshot: WindowSnapshot) -> u64 {
        let mut guard = self.inner.write().expect("mru lock poisoned");
        guard.1.apply_snapshot(snapshot);
        guard.0 += 1;
        guard.0
    }

    pub fn apply_event(&self, ev: &QtileRsEvent) -> (MruEventEffect, u64) {
        let mut guard = self.inner.write().expect("mru lock poisoned");
        let (effect, mutated) = guard.1.apply_event_tracked(ev);
        if mutated {
            guard.0 += 1;
        }
        (effect, guard.0)
    }

    pub fn advance_sequence(&self, seq: u64) {
        if seq != 0 {
            self.inner
                .write()
                .expect("mru lock poisoned")
                .1
                .advance_sequence(seq);
        }
    }

    pub fn reset_sequence(&self) {
        self.inner
            .write()
            .expect("mru lock poisoned")
            .1
            .reset_sequence();
    }
}

/// Background `qtile-rs` subscriber with subscribe-first ordering, automatic reconnect,
/// snapshot re-sync, and coalesced UI wakeups.
pub struct QtileRsSubscriber {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl QtileRsSubscriber {
    /// Spawn the subscriber thread. `on_update` is called with the latest MRU window list
    /// when new state is available (coalesced while the event loop has not drained the
    /// previous wakeup yet).
    pub fn spawn<F>(client: QtileRsClient, mru: Arc<SharedMruState>, on_update: F) -> Self
    where
        F: Fn(Vec<WindowEntry>) + Send + 'static,
    {
        let mru_cb = Arc::clone(&mru);
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wp_cb = Arc::clone(&wake_pending);
        Self::spawn_coalesced(client, mru, wake_pending, move || {
            wp_cb.store(false, Ordering::Release);
            on_update(mru_cb.windows());
        })
    }

    /// Spawn the subscriber thread using a shared `wake_pending` flag to coalesce wakeups.
    pub fn spawn_coalesced<F>(
        client: QtileRsClient,
        mru: Arc<SharedMruState>,
        wake_pending: Arc<AtomicBool>,
        on_wake: F,
    ) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let notify = move || {
            if !wake_pending.swap(true, Ordering::AcqRel) {
                on_wake();
            }
        };

        let handle = std::thread::Builder::new()
            .name("qtile-rs-sub".into())
            .spawn(move || {
                let mut backoff = Duration::from_millis(100);
                let max_backoff = Duration::from_secs(2);
                let mut logged_disconnect = false;

                while !stop_clone.load(Ordering::Relaxed) {
                    // 1. Subscribe FIRST so no event emitted between snapshot and stream open
                    //    can be lost in the handoff window.
                    mru.reset_sequence();
                    let (mut stream, mut line_buf) = match client.connect_subscribe() {
                        Ok(pair) => pair,
                        Err(e) => {
                            if !logged_disconnect {
                                log::warn!(
                                    "Waiting for qtile-rs socket {:?}: {e}",
                                    client.socket_path()
                                );
                                logged_disconnect = true;
                            }
                            sleep_interruptible(backoff, &stop_clone);
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }
                    };

                    // Drain events already buffered before `fetch_snapshot()` starts; the upcoming
                    // snapshot is strictly newer than anything emitted prior to sending `windows`.
                    let (pre_events, pre_eof) = match drain_ready_events(&mut stream, &mut line_buf)
                    {
                        Ok(pair) => pair,
                        Err(e) => {
                            log::warn!("qtile-rs pre-snapshot drain error: {e}; reconnecting");
                            sleep_interruptible(backoff, &stop_clone);
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }
                    };
                    for ev in &pre_events {
                        mru.advance_sequence(ev.sequence);
                    }

                    // 2. Fetch the initial snapshot while `subscribe` is already buffering events.
                    let snapshot = match client.fetch_snapshot() {
                        Ok(snapshot) => snapshot,
                        Err(e) => {
                            if !logged_disconnect {
                                log::warn!("qtile-rs initial snapshot failed: {e}");
                                logged_disconnect = true;
                            }
                            sleep_interruptible(backoff, &stop_clone);
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }
                    };
                    // Reconcile any events buffered during `fetch_snapshot()` (and any follow-up
                    // reconciliation fetches) before waking the UI so a pre-snapshot `client_focus`
                    // cannot regress the authoritative snapshot focused window.
                    let reconcile = apply_and_reconcile_snapshot(
                        &client,
                        &mru,
                        &mut stream,
                        &mut line_buf,
                        snapshot,
                        pre_eof,
                    );
                    let mut stream_closed = reconcile.stream_closed;

                    notify();
                    if logged_disconnect {
                        log::info!("Reconnected to qtile-rs at {:?}", client.socket_path());
                        logged_disconnect = false;
                    }

                    // Measure idle stream health strictly AFTER initial snapshot success.
                    let session_healthy_since = Instant::now();
                    let mut saw_healthy_event = false;
                    let mut refresh_deadline: Option<Instant> = reconcile
                        .needs_deferred_refresh
                        .then(|| Instant::now() + LAYOUT_SNAPSHOT_DEBOUNCE);

                    // 3. Stream NDJSON event lines, preserving partial lines across read timeouts.
                    while !stream_closed && !stop_clone.load(Ordering::Relaxed) {
                        if let Some(dl) = refresh_deadline
                            && Instant::now() >= dl
                        {
                            refresh_deadline = None;
                            match client.fetch_snapshot() {
                                Ok(snap) => {
                                    let reconcile = apply_and_reconcile_snapshot(
                                        &client,
                                        &mru,
                                        &mut stream,
                                        &mut line_buf,
                                        snap,
                                        stream_closed,
                                    );
                                    stream_closed = reconcile.stream_closed;
                                    if reconcile.needs_deferred_refresh {
                                        refresh_deadline =
                                            Some(Instant::now() + LAYOUT_SNAPSHOT_DEBOUNCE);
                                    }
                                    notify();
                                }
                                Err(e) => {
                                    log::warn!("qtile-rs deferred snapshot refresh failed: {e}");
                                    refresh_deadline =
                                        Some(Instant::now() + LAYOUT_SNAPSHOT_DEBOUNCE);
                                }
                            }
                            if stream_closed {
                                break;
                            }
                        }

                        let read_timeout = match refresh_deadline {
                            Some(dl) => dl
                                .saturating_duration_since(Instant::now())
                                .clamp(Duration::from_millis(1), SUBSCRIBE_READ_TIMEOUT),
                            None => SUBSCRIBE_READ_TIMEOUT,
                        };
                        let _ = stream.set_read_timeout(Some(read_timeout));

                        match line_buf.read_next_line(&mut stream) {
                            Ok(None) => {
                                log::warn!("qtile-rs subscribe stream closed; reconnecting");
                                break;
                            }
                            Ok(Some(line)) => {
                                if line.trim().is_empty() {
                                    continue;
                                }
                                match parse_subscribe_event(&line) {
                                    Ok(ev) => {
                                        saw_healthy_event = true;
                                        backoff = Duration::from_millis(100);
                                        let (effect, _) = mru.apply_event(&ev);
                                        match effect {
                                            MruEventEffect::Changed => notify(),
                                            MruEventEffect::NeedsSnapshot => {
                                                if ev.kind == QtileRsEventKind::LayoutChange {
                                                    refresh_deadline.get_or_insert_with(|| {
                                                        Instant::now() + LAYOUT_SNAPSHOT_DEBOUNCE
                                                    });
                                                } else {
                                                    refresh_deadline = None;
                                                    match client.fetch_snapshot() {
                                                        Ok(snap) => {
                                                            let reconcile =
                                                                apply_and_reconcile_snapshot(
                                                                    &client,
                                                                    &mru,
                                                                    &mut stream,
                                                                    &mut line_buf,
                                                                    snap,
                                                                    stream_closed,
                                                                );
                                                            stream_closed = reconcile.stream_closed;
                                                            if reconcile.needs_deferred_refresh {
                                                                refresh_deadline = Some(
                                                                    Instant::now()
                                                                        + LAYOUT_SNAPSHOT_DEBOUNCE,
                                                                );
                                                            }
                                                        }
                                                        Err(e) => {
                                                            log::warn!(
                                                                "qtile-rs event snapshot refresh failed: {e}"
                                                            );
                                                            refresh_deadline = Some(
                                                                Instant::now()
                                                                    + LAYOUT_SNAPSHOT_DEBOUNCE,
                                                            );
                                                        }
                                                    }
                                                    notify();
                                                    if stream_closed {
                                                        break;
                                                    }
                                                }
                                            }
                                            MruEventEffect::Unchanged => {}
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!("Ignoring malformed qtile-rs event: {e}");
                                    }
                                }
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::TimedOut =>
                            {
                                if !saw_healthy_event
                                    && session_healthy_since.elapsed() >= HEALTHY_SESSION_DURATION
                                {
                                    backoff = Duration::from_millis(100);
                                }
                                continue;
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => {
                                log::warn!("qtile-rs subscribe read error: {e}; reconnecting");
                                break;
                            }
                        }
                    }

                    if should_reset_backoff(
                        saw_healthy_event,
                        session_healthy_since.elapsed(),
                        HEALTHY_SESSION_DURATION,
                    ) {
                        backoff = Duration::from_millis(100);
                    }
                    if !stop_clone.load(Ordering::Relaxed) {
                        sleep_interruptible(backoff, &stop_clone);
                        backoff = (backoff * 2).min(max_backoff);
                    }
                }
            })
            .expect("failed to spawn qtile-rs-sub thread");

        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for QtileRsSubscriber {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

const MAX_SNAPSHOT_RECONCILE_ROUNDS: usize = 4;

struct ReconcileOutcome {
    stream_closed: bool,
    needs_deferred_refresh: bool,
}

/// Apply `snapshot` to `mru` and reconcile any subscribe events buffered while
/// `fetch_snapshot()` (or a follow-up reconciliation fetch) was in flight.
/// Reports whether the subscribe stream closed and whether unresolved conflicts
/// remain after exhausting the retry cap so the caller can schedule a deferred refresh.
fn apply_and_reconcile_snapshot(
    client: &QtileRsClient,
    mru: &SharedMruState,
    stream: &mut UnixStream,
    line_buf: &mut LineBuffer,
    snapshot: WindowSnapshot,
    mut stream_closed: bool,
) -> ReconcileOutcome {
    let mut snap_has_seq = snapshot.sequence.is_some();
    let mut snap_focused = snapshot.focused_wid.clone();
    let _ = mru.apply_snapshot(snapshot);
    let mut needs_deferred_refresh = false;

    for round in 0..=MAX_SNAPSHOT_RECONCILE_ROUNDS {
        if stream_closed {
            break;
        }
        let (handoff_events, eof) = match drain_ready_events(stream, line_buf) {
            Ok(pair) => pair,
            Err(e) => {
                log::warn!("qtile-rs post-snapshot drain error: {e}; reconnecting");
                stream_closed = true;
                break;
            }
        };
        stream_closed = eof;
        if handoff_events.is_empty() {
            break;
        }

        let mut needs_reconcile = false;
        if snap_has_seq {
            for ev in &handoff_events {
                let (effect, _) = mru.apply_event(ev);
                if effect == MruEventEffect::NeedsSnapshot {
                    needs_reconcile = true;
                }
            }
        } else {
            let mut last_focus: Option<Option<String>> = None;
            for ev in &handoff_events {
                if ev.kind == QtileRsEventKind::ClientFocus {
                    mru.advance_sequence(ev.sequence);
                    last_focus = Some(ev.window_id.clone());
                } else {
                    let (effect, _) = mru.apply_event(ev);
                    if effect == MruEventEffect::NeedsSnapshot {
                        needs_reconcile = true;
                    }
                }
            }
            if let Some(focus_wid) = last_focus
                && focus_wid != snap_focused
            {
                needs_reconcile = true;
            }
        }

        if !needs_reconcile {
            break;
        }
        if round == MAX_SNAPSHOT_RECONCILE_ROUNDS {
            needs_deferred_refresh = !stream_closed;
            break;
        }
        match client.fetch_snapshot() {
            Ok(next_snap) => {
                snap_has_seq = next_snap.sequence.is_some();
                snap_focused = next_snap.focused_wid.clone();
                let _ = mru.apply_snapshot(next_snap);
            }
            Err(_) => {
                needs_deferred_refresh = !stream_closed;
                break;
            }
        }
    }

    ReconcileOutcome {
        stream_closed,
        needs_deferred_refresh,
    }
}

fn drain_ready_events(
    stream: &mut UnixStream,
    line_buf: &mut LineBuffer,
) -> io::Result<(Vec<QtileRsEvent>, bool)> {
    stream.set_nonblocking(true)?;
    let mut events = Vec::new();
    let res = loop {
        match line_buf.read_next_line(stream) {
            Ok(None) => break Ok((events, true)),
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                match parse_subscribe_event(&line) {
                    Ok(ev) => events.push(ev),
                    Err(e) => log::warn!("Ignoring malformed qtile-rs event: {e}"),
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                break Ok((events, false));
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(e),
        }
    };
    let _ = stream.set_nonblocking(false);
    res
}

fn should_reset_backoff(
    saw_healthy_event: bool,
    idle_after_snapshot: Duration,
    healthy_threshold: Duration,
) -> bool {
    !saw_healthy_event && idle_after_snapshot >= healthy_threshold
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(25);
    let mut remaining = dur;
    while !remaining.is_zero() && !stop.load(Ordering::Relaxed) {
        let slice = remaining.min(step);
        std::thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::{Mutex, mpsc};

    #[test]
    fn encode_and_parse_wire_command_and_status_codes() {
        let kwargs = serde_json::Map::new();
        let raw = encode_command(
            &[vec![json!("window"), json!(42)]],
            "focus",
            &[],
            &kwargs,
            false,
        )
        .unwrap();
        let parsed: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(parsed, json!([[["window", 42]], "focus", [], {}, false]));

        let (st, val) = parse_command_response(br#"[0, {"ok": true}]"#).unwrap();
        assert_eq!(st, IPC_STATUS_OK);
        assert_eq!(val, json!({"ok": true}));

        let (st1, _) = parse_command_response(br#"[1, "no such window"]"#).unwrap();
        assert_eq!(st1, IPC_STATUS_COMMAND_ERROR);

        let (st2, _) = parse_command_response(br#"[2, "internal error"]"#).unwrap();
        assert_eq!(st2, IPC_STATUS_EXCEPTION);

        assert!(parse_command_response(br#"{"not":"array"}"#).is_err());
    }

    #[test]
    fn parses_windows_and_groups_snapshot() {
        let groups = parse_groups_map(&json!({
            "1": { "label": "term" },
            "www": { "label": "W" }
        }));
        let snap = parse_windows_snapshot(
            &json!([
                { "id": 10, "name": "Ghostty", "wm_class": ["ghostty", "Ghostty"], "group": "1" },
                { "id": 20, "name": "Safari", "wm_class": "com.apple.Safari", "group": "www", "focused": true }
            ]),
            &groups,
        );
        assert_eq!(snap.focused_wid.as_deref(), Some("20"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].id, "10");
        assert_eq!(snap.windows[0].class, "ghostty");
        assert_eq!(snap.windows[0].group_label, "term");
        assert_eq!(snap.windows[1].id, "20");
        assert_eq!(snap.windows[1].class, "com.apple.Safari");
        assert_eq!(snap.windows[1].group_label, "W");
    }

    #[test]
    fn mru_tracker_reconciles_focus_manage_kill_and_snapshot() {
        let mut tracker = MruTracker::new();
        let mut labels = HashMap::new();
        labels.insert("1".into(), "One".into());
        labels.insert("2".into(), "Two".into());

        tracker.apply_snapshot(WindowSnapshot {
            windows: vec![
                WindowEntry {
                    id: "10".into(),
                    name: "A".into(),
                    class: "kitty".into(),
                    group_name: "1".into(),
                    group_label: "One".into(),
                },
                WindowEntry {
                    id: "20".into(),
                    name: "B".into(),
                    class: "firefox".into(),
                    group_name: "2".into(),
                    group_label: "Two".into(),
                },
            ],
            focused_wid: Some("20".into()),
            group_labels: labels,
            sequence: None,
        });
        assert_eq!(tracker.windows()[0].id, "20");
        assert_eq!(tracker.windows()[1].id, "10");

        // Focusing window 10 moves it to index 0.
        let ev = parse_subscribe_event(r#"{"sequence":1,"event":"client_focus","window_id":10}"#)
            .unwrap();
        assert_eq!(tracker.apply_event(&ev), MruEventEffect::Changed);
        assert_eq!(tracker.windows()[0].id, "10");

        // Duplicate sequence is ignored.
        assert_eq!(tracker.apply_event(&ev), MruEventEffect::Unchanged);

        // New window 30 managed with inline metadata appends cleanly.
        let ev2 = parse_subscribe_event(
            r#"{"sequence":2,"event":"client_managed","window_id":30,"name":"C","wm_class":"code","group":"2"}"#,
        )
        .unwrap();
        assert_eq!(tracker.apply_event(&ev2), MruEventEffect::Changed);
        assert_eq!(tracker.windows().len(), 3);
        assert_eq!(tracker.windows()[2].id, "30");
        assert_eq!(tracker.windows()[2].group_label, "Two");

        // Killing window 20 removes it without disturbing 10 -> 30 order.
        let ev3 = parse_subscribe_event(r#"{"sequence":3,"event":"client_killed","window_id":20}"#)
            .unwrap();
        assert_eq!(tracker.apply_event(&ev3), MruEventEffect::Changed);
        let ids: Vec<&str> = tracker.windows().iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, vec!["10", "30"]);
    }

    #[test]
    fn client_and_subscriber_speak_real_unix_socket_and_reconnect() {
        let sock =
            std::env::temp_dir().join(format!("qalttab_qtile_rs_unit_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        let commands = Arc::new(Mutex::new(Vec::<Value>::new()));
        let commands_c = Arc::clone(&commands);
        let sub_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sub_count_c = Arc::clone(&sub_count);
        let win_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let win_count_c = Arc::clone(&win_count);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_srv_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        commands_c.lock().unwrap().push(parsed.clone());
                        let name = parsed[1].as_str().unwrap_or("");
                        match name {
                            "groups" => {
                                let _ = stream.write_all(
                                    br#"[0, {"1": {"label": "Dev"}, "2": {"label": "Web"}}]"#,
                                );
                            }
                            "windows" => {
                                let count = sub_count_c.load(Ordering::Relaxed);
                                let body = if count <= 1 {
                                    r#"[0, [{"id": 101, "name": "Term", "wm_class": ["kitty", "Kitty"], "group": "1", "focused": true}, {"id": 202, "name": "Browser", "wm_class": "Safari", "group": "2"}]]"#
                                } else {
                                    r#"[0, [{"id": 101, "name": "Term", "wm_class": ["kitty", "Kitty"], "group": "1"}, {"id": 303, "name": "Editor", "wm_class": "Code", "group": "1", "focused": true}]]"#
                                };
                                let _ = stream.write_all(body.as_bytes());
                                let _ = stream.flush();
                                win_count_c.fetch_add(1, Ordering::Release);
                            }
                            "subscribe" => {
                                let n = sub_count_c.fetch_add(1, Ordering::Relaxed);
                                let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                                let _ = stream.flush();
                                let stop_sub = Arc::clone(&stop_srv_c);
                                let win_c = Arc::clone(&win_count_c);
                                std::thread::spawn(move || {
                                    let target_wins = n + 1;
                                    while !stop_sub.load(Ordering::Relaxed)
                                        && win_c.load(Ordering::Acquire) < target_wins
                                    {
                                        std::thread::sleep(Duration::from_millis(5));
                                    }
                                    // Emit live events strictly after initial `windows` snapshot.
                                    std::thread::sleep(Duration::from_millis(20));
                                    if n == 0 {
                                        let _ = stream.write_all(
                                            b"{\"sequence\":1,\"event\":\"client_focus\",\"window_id\":202}\n",
                                        );
                                        let _ = stream.flush();
                                        // Drop first stream to verify automatic reconnect + snapshot resync.
                                    } else {
                                        let _ = stream.write_all(
                                            b"{\"sequence\":1,\"event\":\"client_killed\",\"window_id\":101}\n",
                                        );
                                        let _ = stream.flush();
                                        let _keep_open = stream;
                                        while !stop_sub.load(Ordering::Relaxed) {
                                            std::thread::sleep(Duration::from_millis(20));
                                        }
                                    }
                                });
                            }
                            "toscreen" | "focus" | "bring_to_front" | "kill" => {
                                let _ = stream.write_all(b"[0, null]");
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"unknown command\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let (tx, rx) = mpsc::channel::<Vec<WindowEntry>>();
        let subscriber = QtileRsSubscriber::spawn(client.clone(), Arc::clone(&mru), move |wins| {
            let _ = tx.send(wins);
        });

        // Wait until reconnect + second subscribe's client_killed leaves only window "303".
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        let mut saw_focus_202 = false;
        let mut saw_resync_303_only = false;
        while std::time::Instant::now() < deadline {
            if let Ok(wins) = rx.recv_timeout(Duration::from_millis(100)) {
                if wins.first().map(|w| w.id.as_str()) == Some("202") {
                    saw_focus_202 = true;
                }
                if wins.len() == 1 && wins[0].id == "303" {
                    saw_resync_303_only = true;
                    break;
                }
            }
        }
        assert!(saw_focus_202, "expected live client_focus for window 202");
        assert!(
            saw_resync_303_only,
            "expected reconnect snapshot resync + client_killed leaving 303"
        );

        // Verify direct JSON focus (group.toscreen + window.focus) and kill without eval.
        let mut groups = HashMap::new();
        groups.insert("303".into(), "1".into());
        let focused = client.focus_candidates(&["303".into()], &groups).unwrap();
        assert_eq!(focused.as_deref(), Some("303"));
        client.kill_window("303").unwrap();

        drop(subscriber);
        stop_srv.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);

        let recorded = commands.lock().unwrap();
        assert!(
            recorded
                .iter()
                .all(|c| c[1] != "eval" && c[1] != "fire_user_hook"),
            "qtile-rs must never call eval or fire_user_hook"
        );
        assert!(recorded.iter().any(|c| c[1] == "toscreen"));
        assert!(recorded.iter().any(|c| c[1] == "focus"));
        assert!(recorded.iter().any(|c| c[1] == "kill"));

        // Verify subscribe-first ordering: first command on each connection cycle is `subscribe`.
        assert_eq!(recorded[0][1], "subscribe");
    }

    #[test]
    fn line_buffer_preserves_partial_line_across_timeouts() {
        struct TrickleReader<'a> {
            steps: &'a [Result<&'static [u8], io::ErrorKind>],
            idx: usize,
        }
        impl Read for TrickleReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.idx >= self.steps.len() {
                    return Ok(0);
                }
                let step = self.steps[self.idx];
                self.idx += 1;
                match step {
                    Ok(bytes) => {
                        let n = bytes.len().min(buf.len());
                        buf[..n].copy_from_slice(&bytes[..n]);
                        Ok(n)
                    }
                    Err(kind) => Err(io::Error::new(kind, "simulated timeout")),
                }
            }
        }

        let mut reader = TrickleReader {
            steps: &[
                Ok(br#"{"sequence":1,"event":"client_"#),
                Err(io::ErrorKind::TimedOut),
                Ok(br#"focus","window_id":42}"#),
                Err(io::ErrorKind::WouldBlock),
                Ok(b"\n"),
            ],
            idx: 0,
        };
        let mut line_buf = LineBuffer::new(1024);

        assert_eq!(
            line_buf.read_next_line(&mut reader).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            line_buf.read_next_line(&mut reader).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let line = line_buf.read_next_line(&mut reader).unwrap().unwrap();
        let ev = parse_subscribe_event(&line).unwrap();
        assert_eq!(ev.kind, QtileRsEventKind::ClientFocus);
        assert_eq!(ev.window_id.as_deref(), Some("42"));
    }

    #[test]
    fn call_raw_enforces_total_deadline_against_trickling_server() {
        let sock =
            std::env::temp_dir().join(format!("qalttab_deadline_test_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let _ = stream.read_to_end(&mut req);
            // Trickle one byte every 60ms so per-read timeout of 180ms would never fire.
            for _ in 0..8 {
                if stream.write_all(b" ").is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(60));
            }
        });

        let client = QtileRsClient::new(sock.clone()).with_timeout(Duration::from_millis(180));
        let start = Instant::now();
        let res = client.call_raw(&[], "windows", &[]);
        assert!(res.is_err(), "trickling response must hit total deadline");
        assert!(start.elapsed() < Duration::from_millis(500));

        let _ = srv.join();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn subscriber_uses_subscribe_before_snapshot_and_coalesces_wakeups() {
        let sock = std::env::temp_dir().join(format!(
            "qalttab_sub_first_test_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let order_c = Arc::clone(&order);
        let (push_tx, push_rx) = mpsc::channel::<String>();
        let push_rx = Arc::new(Mutex::new(push_rx));
        let win_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let win_calls_c = Arc::clone(&win_calls);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        let name = parsed[1].as_str().unwrap_or("").to_owned();
                        order_c.lock().unwrap().push(name.clone());
                        match name.as_str() {
                            "subscribe" => {
                                let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                                let _ = stream.flush();
                                let stop_s = Arc::clone(&stop_c);
                                let rx = Arc::clone(&push_rx);
                                std::thread::spawn(move || {
                                    while !stop_s.load(Ordering::Relaxed) {
                                        if let Ok(line) = rx
                                            .lock()
                                            .unwrap()
                                            .recv_timeout(Duration::from_millis(10))
                                            && (stream.write_all(line.as_bytes()).is_err()
                                                || stream.flush().is_err())
                                        {
                                            break;
                                        }
                                    }
                                });
                            }
                            "groups" => {
                                let _ = stream.write_all(br#"[0, {"1": {"label": "1"}}]"#);
                            }
                            "windows" => {
                                let n = win_calls_c.fetch_add(1, Ordering::Relaxed);
                                if n == 0 {
                                    // Snapshot at sequence 0 shows window 1 focused; immediately emit
                                    // post-snapshot sequence 1 focusing window 2 in the handoff window.
                                    let _ = stream.write_all(
                                        br#"[0, {"sequence": 0, "windows": [{"id": 1, "name": "A", "group": "1", "focused": true}, {"id": 2, "name": "B", "group": "1"}]}]"#,
                                    );
                                    let _ = push_tx.send(
                                        "{\"sequence\":1,\"event\":\"client_focus\",\"window_id\":2}\n"
                                            .into(),
                                    );
                                } else {
                                    let _ = stream.write_all(
                                        br#"[0, {"sequence": 1, "windows": [{"id": 1, "name": "A", "group": "1"}, {"id": 2, "name": "B", "group": "1", "focused": true}]}]"#,
                                    );
                                }
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"err\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let wake_pending = Arc::new(AtomicBool::new(false));
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wakes_c = Arc::clone(&wakes);
        let sub = QtileRsSubscriber::spawn_coalesced(
            client,
            Arc::clone(&mru),
            Arc::clone(&wake_pending),
            move || {
                wakes_c.fetch_add(1, Ordering::Relaxed);
            },
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let (rev, wins) = mru.snapshot();
            if rev >= 2 && wins.first().map(|w| w.id.as_str()) == Some("2") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let (rev, wins) = mru.snapshot();
        assert!(
            rev >= 2,
            "expected rev>=2, got rev={rev}, wins={wins:?}, order={:?}",
            order.lock().unwrap()
        );
        assert_eq!(wins[0].id, "2", "buffered subscribe event must not be lost");
        // Both snapshot and event happened while wake_pending stayed true -> 1 coalesced wake.
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(order.lock().unwrap()[0], "subscribe");

        drop(sub);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn pre_snapshot_buffered_focus_does_not_regress_authoritative_snapshot() {
        let sock =
            std::env::temp_dir().join(format!("qalttab_presnap_focus_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        match parsed[1].as_str().unwrap_or("") {
                            "subscribe" => {
                                // Older client_focus(40) buffered BEFORE windows snapshot runs.
                                let _ = stream.write_all(
                                    b"[0, \"subscribed\"]\n{\"sequence\":1,\"event\":\"client_focus\",\"window_id\":40}\n",
                                );
                                let _ = stream.flush();
                                let stop_s = Arc::clone(&stop_c);
                                std::thread::spawn(move || {
                                    let _keep = stream;
                                    while !stop_s.load(Ordering::Relaxed) {
                                        std::thread::sleep(Duration::from_millis(15));
                                    }
                                });
                            }
                            "groups" => {
                                let _ = stream.write_all(br#"[0, {"1": {"label": "1"}}]"#);
                            }
                            "windows" => {
                                // Authoritative snapshot reports win 50 focused.
                                let _ = stream.write_all(
                                    br#"[0, [{"id": 40, "name": "Old", "group": "1"}, {"id": 50, "name": "New", "group": "1", "focused": true}]]"#,
                                );
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"err\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let sub = QtileRsSubscriber::spawn(client, Arc::clone(&mru), |_| {});

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && mru.snapshot().0 == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Give subscriber time to process any buffered subscribe stream bytes.
        std::thread::sleep(Duration::from_millis(120));

        let (_rev, wins) = mru.snapshot();
        assert_eq!(
            wins.first().map(|w| w.id.as_str()),
            Some("50"),
            "older buffered client_focus(40) must not regress authoritative snapshot focused win 50: {wins:?}"
        );

        drop(sub);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn connect_subscribe_enforces_total_deadline_against_trickling_ack() {
        let sock =
            std::env::temp_dir().join(format!("qalttab_sub_deadline_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let _ = stream.read_to_end(&mut req);
            // Trickle a valid ack 1 byte every 25ms (18 * 25ms = 450ms > 150ms deadline).
            for &b in b"[0, \"subscribed\"]\n" {
                if stream.write_all(&[b]).is_err() {
                    break;
                }
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(25));
            }
        });

        let client = QtileRsClient::new(sock.clone()).with_timeout(Duration::from_millis(150));
        let start = Instant::now();
        let res = client.connect_subscribe();
        assert!(
            res.is_err(),
            "trickling subscribe ack must hit total deadline instead of succeeding"
        );
        assert!(start.elapsed() < Duration::from_millis(400));

        let _ = srv.join();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn connect_subscribe_falls_back_on_eof_json_error_without_newline() {
        let sock = std::env::temp_dir().join(format!(
            "qalttab_sub_eof_fallback_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let seen_args = Arc::new(Mutex::new(Vec::<Vec<Value>>::new()));
        let seen_args_c = Arc::clone(&seen_args);

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        let args = parsed[2].as_array().cloned().unwrap_or_default();
                        seen_args_c.lock().unwrap().push(args.clone());
                        if !args.is_empty() {
                            // Standard qtile-rs error response at EOF with NO trailing newline.
                            let _ = stream.write_all(br#"[1, "subscribe takes no arguments"]"#);
                            let _ = stream.flush();
                        } else {
                            let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                            let _ = stream.flush();
                            let stop_s = Arc::clone(&stop_c);
                            std::thread::spawn(move || {
                                let _keep = stream;
                                while !stop_s.load(Ordering::Relaxed) {
                                    std::thread::sleep(Duration::from_millis(15));
                                }
                            });
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone()).with_timeout(Duration::from_secs(1));
        let res = client.connect_subscribe();
        assert!(
            res.is_ok(),
            "EOF JSON error reply without newline must trigger zero-arg fallback: {:?}",
            res.err()
        );
        let calls = seen_args.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(!calls[0].is_empty());
        assert!(calls[1].is_empty());

        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn shared_mru_increments_revision_on_needs_snapshot_inline_mutation() {
        let mru = SharedMruState::new();
        let (rev0, _) = mru.snapshot();
        let ev = parse_subscribe_event(
            r#"{"sequence":1,"event":"client_focus","window_id":99,"name":"New","group":"1"}"#,
        )
        .unwrap();
        let (effect, rev1) = mru.apply_event(&ev);
        assert_eq!(effect, MruEventEffect::NeedsSnapshot);
        let (snap_rev, wins) = mru.snapshot();
        assert_eq!(snap_rev, rev1);
        assert_eq!(wins[0].id, "99");
        assert!(
            rev1 > rev0,
            "published MRU list mutated without incrementing revision (rev0={rev0}, rev1={rev1})"
        );
    }

    #[test]
    fn subscriber_debounces_layout_change_snapshot_burst() {
        let sock = std::env::temp_dir().join(format!(
            "qalttab_layout_debounce_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let windows_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let windows_calls_c = Arc::clone(&windows_calls);
        let (sub_tx, sub_rx) = mpsc::channel::<String>();
        let sub_rx = Arc::new(Mutex::new(sub_rx));

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        match parsed[1].as_str().unwrap_or("") {
                            "subscribe" => {
                                let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                                let _ = stream.flush();
                                let stop_s = Arc::clone(&stop_c);
                                let rx = Arc::clone(&sub_rx);
                                std::thread::spawn(move || {
                                    while !stop_s.load(Ordering::Relaxed) {
                                        if let Ok(line) = rx
                                            .lock()
                                            .unwrap()
                                            .recv_timeout(Duration::from_millis(10))
                                            && (stream.write_all(line.as_bytes()).is_err()
                                                || stream.flush().is_err())
                                        {
                                            break;
                                        }
                                    }
                                });
                            }
                            "groups" => {
                                let _ = stream.write_all(br#"[0, {"1": {"label": "1"}}]"#);
                            }
                            "windows" => {
                                windows_calls_c.fetch_add(1, Ordering::Relaxed);
                                let _ = stream.write_all(
                                    br#"[0, [{"id": 1, "name": "A", "group": "1", "focused": true}]]"#,
                                );
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"err\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let sub = QtileRsSubscriber::spawn(client, Arc::clone(&mru), |_| {});

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && windows_calls.load(Ordering::Relaxed) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(windows_calls.load(Ordering::Relaxed), 1);

        // Emit a burst of 8 layout_change events.
        for seq in 1..=8 {
            sub_tx
                .send(format!(
                    "{{\"sequence\":{seq},\"event\":\"layout_change\"}}\n"
                ))
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(350));

        let total = windows_calls.load(Ordering::Relaxed);
        assert!(
            (2..=3).contains(&total),
            "burst of 8 layout_change events must debounce into ~1 refresh (expected 2..=3 windows calls, got {total})"
        );

        drop(sub);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn handoff_focus_event_during_snapshot_reconciles_without_regressing_focused_window() {
        let sock =
            std::env::temp_dir().join(format!("qalttab_handoff_focus_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let windows_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let windows_calls_c = Arc::clone(&windows_calls);
        let (push_tx, push_rx) = mpsc::channel::<String>();
        let push_tx_srv = push_tx.clone();
        let push_rx = Arc::new(Mutex::new(push_rx));

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut groups_calls = 0usize;
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        match parsed[1].as_str().unwrap_or("") {
                            "subscribe" => {
                                let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                                let _ = stream.flush();
                                let stop_s = Arc::clone(&stop_c);
                                let rx = Arc::clone(&push_rx);
                                std::thread::spawn(move || {
                                    while !stop_s.load(Ordering::Relaxed) {
                                        if let Ok(line) = rx
                                            .lock()
                                            .unwrap()
                                            .recv_timeout(Duration::from_millis(10))
                                            && (stream.write_all(line.as_bytes()).is_err()
                                                || stream.flush().is_err())
                                        {
                                            break;
                                        }
                                    }
                                });
                            }
                            "groups" => {
                                groups_calls += 1;
                                // Emit stale pre-snapshot focus(40) during BOTH the initial fetch
                                // and the second reconciliation fetch to verify reconciliation
                                // continues across follow-up unsequenced snapshot fetches.
                                if groups_calls <= 2 {
                                    let _ = push_tx_srv.send(format!(
                                        "{{\"sequence\":{groups_calls},\"event\":\"client_focus\",\"window_id\":40}}\n"
                                    ));
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                                let _ = stream.write_all(br#"[0, {"1": {"label": "1"}}]"#);
                            }
                            "windows" => {
                                windows_calls_c.fetch_add(1, Ordering::Relaxed);
                                // Authoritative snapshot has win 50 focused (no sequence field).
                                let _ = stream.write_all(
                                    br#"[0, [{"id": 40, "name": "Old", "group": "1"}, {"id": 50, "name": "New", "group": "1", "focused": true}]]"#,
                                );
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"err\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let sub = QtileRsSubscriber::spawn(client, Arc::clone(&mru), |_| {});

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && windows_calls.load(Ordering::Relaxed) < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));

        assert!(
            windows_calls.load(Ordering::Relaxed) >= 3,
            "expected reconciliation across follow-up fetch (>= 3 windows calls, got {})",
            windows_calls.load(Ordering::Relaxed)
        );
        let (_rev, wins) = mru.snapshot();
        assert_eq!(
            wins.first().map(|w| w.id.as_str()),
            Some("50"),
            "stale focus buffered during second reconciliation fetch must not override snapshot"
        );

        // Once reconciliation settles, live focus events must still update MRU normally.
        push_tx
            .send("{\"sequence\":3,\"event\":\"client_focus\",\"window_id\":40}\n".into())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && mru.snapshot().1.first().map(|w| w.id.as_str()) != Some("40")
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(mru.snapshot().1.first().map(|w| w.id.as_str()), Some("40"));

        drop(sub);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn line_buffer_stream_mode_keeps_lf_framing_at_eof() {
        let mut reader =
            io::Cursor::new(b"{\"sequence\":1,\"event\":\"client_focus\",\"window_id\":42}");
        let mut line_buf = LineBuffer::new(1024);
        assert_eq!(line_buf.read_next_line(&mut reader).unwrap(), None);
    }

    #[test]
    fn inline_group_change_updates_group_label() {
        let mut tracker = MruTracker::new();
        let mut labels = HashMap::new();
        labels.insert("1".into(), "Dev".into());
        labels.insert("2".into(), "Web".into());
        tracker.apply_snapshot(WindowSnapshot {
            windows: vec![WindowEntry {
                id: "10".into(),
                name: "Term".into(),
                class: "kitty".into(),
                group_name: "1".into(),
                group_label: "Dev".into(),
            }],
            focused_wid: Some("10".into()),
            group_labels: labels,
            sequence: None,
        });

        let moved = parse_subscribe_event(
            r#"{"sequence":1,"event":"client_focus","window_id":10,"group":"2"}"#,
        )
        .unwrap();
        assert_eq!(tracker.apply_event(&moved), MruEventEffect::Changed);
        assert_eq!(tracker.windows()[0].group_name, "2");
        assert_eq!(tracker.windows()[0].group_label, "Web");

        let moved_unknown = parse_subscribe_event(
            r#"{"sequence":2,"event":"client_focus","window_id":10,"group":"9"}"#,
        )
        .unwrap();
        assert_eq!(tracker.apply_event(&moved_unknown), MruEventEffect::Changed);
        assert_eq!(tracker.windows()[0].group_name, "9");
        assert_eq!(tracker.windows()[0].group_label, "");
    }

    #[test]
    fn discover_unique_qtile_socket_checks_socket_type_and_uniqueness() {
        let dir =
            std::env::temp_dir().join(format!("qalttab_sock_discover_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Regular file with matching prefix must be ignored.
        std::fs::write(dir.join("qtilesocket.regular"), b"not a socket").unwrap();
        assert_eq!(discover_unique_qtile_socket(&dir), None);

        // Single real Unix socket must be discovered.
        let sock1 = dir.join("qtilesocket.one");
        let _l1 = UnixListener::bind(&sock1).unwrap();
        assert_eq!(discover_unique_qtile_socket(&dir), Some(sock1.clone()));

        // Multiple sockets must return None (ambiguous).
        let sock2 = dir.join("qtilesocket.two");
        let _l2 = UnixListener::bind(&sock2).unwrap();
        assert_eq!(discover_unique_qtile_socket(&dir), None);

        drop(_l1);
        drop(_l2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn idle_stream_health_backoff_reset_requires_post_snapshot_duration() {
        assert!(!should_reset_backoff(
            false,
            Duration::from_millis(50),
            HEALTHY_SESSION_DURATION
        ));
        assert!(should_reset_backoff(
            false,
            HEALTHY_SESSION_DURATION,
            HEALTHY_SESSION_DURATION
        ));
        assert!(!should_reset_backoff(
            true,
            Duration::from_secs(5),
            HEALTHY_SESSION_DURATION
        ));
    }

    #[test]
    fn retry_limit_exhausted_snapshot_conflict_schedules_deferred_refresh() {
        let sock = std::env::temp_dir().join(format!(
            "qalttab_retry_limit_deferred_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let windows_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let windows_calls_c = Arc::clone(&windows_calls);
        let (push_tx, push_rx) = mpsc::channel::<String>();
        let push_tx_srv = push_tx.clone();
        let push_rx = Arc::new(Mutex::new(push_rx));
        let conflict_rounds = MAX_SNAPSHOT_RECONCILE_ROUNDS + 1;

        let srv = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut groups_calls = 0usize;
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut req = Vec::new();
                        let _ = stream.read_to_end(&mut req);
                        let parsed: Value = serde_json::from_slice(&req).unwrap();
                        match parsed[1].as_str().unwrap_or("") {
                            "subscribe" => {
                                let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                                let _ = stream.flush();
                                let stop_s = Arc::clone(&stop_c);
                                let rx = Arc::clone(&push_rx);
                                std::thread::spawn(move || {
                                    while !stop_s.load(Ordering::Relaxed) {
                                        if let Ok(line) = rx
                                            .lock()
                                            .unwrap()
                                            .recv_timeout(Duration::from_millis(10))
                                            && (stream.write_all(line.as_bytes()).is_err()
                                                || stream.flush().is_err())
                                        {
                                            break;
                                        }
                                    }
                                });
                            }
                            "groups" => {
                                groups_calls += 1;
                                // Emit a conflicting event during the initial fetch and EVERY
                                // reconciliation retry (including the final retry attempt) so
                                // the retry limit is exhausted with a conflict still pending.
                                if groups_calls <= conflict_rounds {
                                    let _ = push_tx_srv.send(format!(
                                        "{{\"sequence\":{groups_calls},\"event\":\"client_focus\",\"window_id\":40}}\n"
                                    ));
                                    std::thread::sleep(Duration::from_millis(25));
                                }
                                let _ = stream.write_all(br#"[0, {"1": {"label": "1"}}]"#);
                            }
                            "windows" => {
                                let n = windows_calls_c.fetch_add(1, Ordering::Relaxed) + 1;
                                if n <= conflict_rounds {
                                    // Stale snapshot still showing window 50 focused.
                                    let _ = stream.write_all(
                                        br#"[0, [{"id": 40, "name": "Old", "group": "1"}, {"id": 50, "name": "Stale", "group": "1", "focused": true}]]"#,
                                    );
                                } else {
                                    // Deferred refresh sees the settled authoritative window list
                                    // with no further events arriving.
                                    let _ = stream.write_all(
                                        br#"[0, [{"id": 40, "name": "Latest", "group": "1", "focused": true}, {"id": 50, "name": "Stale", "group": "1"}]]"#,
                                    );
                                }
                            }
                            _ => {
                                let _ = stream.write_all(b"[1, \"err\"]");
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let client = QtileRsClient::new(sock.clone());
        let mru = Arc::new(SharedMruState::new());
        let sub = QtileRsSubscriber::spawn(client, Arc::clone(&mru), |_| {});

        let expected_calls = conflict_rounds + 1;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && (windows_calls.load(Ordering::Relaxed) < expected_calls
                || mru.snapshot().1.first().map(|w| w.id.as_str()) != Some("40"))
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        let total_calls = windows_calls.load(Ordering::Relaxed);
        let (_rev, wins) = mru.snapshot();

        drop(sub);
        stop.store(true, Ordering::Relaxed);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);

        assert!(
            total_calls >= expected_calls,
            "retry-limit conflict must schedule a deferred refresh (expected >= {expected_calls} windows calls, got {total_calls})"
        );
        assert_eq!(
            wins.first().map(|w| (w.id.as_str(), w.name.as_str())),
            Some(("40", "Latest")),
            "deferred refresh must converge MRU to settled authoritative snapshot: {wins:?}"
        );
    }
}
