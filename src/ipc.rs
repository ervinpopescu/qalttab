use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::state::{MessageType, Response, WindowEntry};

/// Safety limit on a single IPC payload (16 MiB - easily holds 100,000+ windows).
pub const MAX_IPC_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_PENDING_CONNS: usize = 64;
const PENDING_CONN_TIMEOUT: Duration = Duration::from_secs(2);

/// Returns the socket path to use.
/// If `custom` is `Some`, returns it unchanged (used in tests and `--socket`).
/// Otherwise derives the default from `$XDG_CACHE_HOME` and display environment.
pub fn get_socket_path(custom: Option<&Path>) -> PathBuf {
    if let Some(p) = custom {
        return p.to_owned();
    }
    let display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "macos".into()
            } else {
                "wayland-0".into()
            }
        });
    let cache_home = std::env::var("XDG_CACHE_HOME").unwrap_or_else(|_| "~/.cache".into());
    let expanded = shellexpand::tilde(&cache_home).into_owned();
    Path::new(&expanded)
        .join("qtile")
        .join(format!("qalttab.{display}"))
}

/// Maximum size of a trigger acknowledgment reply from the daemon.
const MAX_TRIGGER_ACK_BYTES: usize = 4096;

/// Send a lightweight trigger message (`cycle_next`, `cycle_prev`, `commit`, `cancel`)
/// to a running `qalttab` instance and validate its JSON success acknowledgment.
pub fn send_trigger(socket_path: &Path, message_type: &str) -> anyhow::Result<()> {
    let mut stream = UnixStream::connect(socket_path)
        .with_context(|| format!("failed to connect to qalttab socket {socket_path:?}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let payload = json!({ "message_type": message_type }).to_string();
    stream.write_all(payload.as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;

    let mut ack = Vec::with_capacity(64);
    let mut limited = stream.take((MAX_TRIGGER_ACK_BYTES + 1) as u64);
    limited.read_to_end(&mut ack)?;
    if ack.len() > MAX_TRIGGER_ACK_BYTES {
        anyhow::bail!("qalttab daemon reply exceeded {MAX_TRIGGER_ACK_BYTES} bytes");
    }
    if ack.is_empty() {
        anyhow::bail!("qalttab daemon closed connection without acknowledgment");
    }
    let parsed: Value = serde_json::from_slice(&ack).with_context(|| {
        format!(
            "invalid qalttab daemon acknowledgment: {}",
            String::from_utf8_lossy(&ack)
        )
    })?;
    if parsed.get("message").and_then(Value::as_str) != Some("success") {
        anyhow::bail!("qalttab daemon rejected trigger {message_type:?}: {parsed}");
    }
    Ok(())
}

pub type ParsedMessage = (MessageType, Vec<WindowEntry>, Option<usize>);

#[derive(Deserialize)]
struct RawIpcMessage {
    #[serde(default)]
    message_type: Option<Value>,
    windows: Option<Value>,
    #[serde(default)]
    focus_index: Option<Value>,
}

/// Fast path struct used when every window entry is well-formed (normal production case).
#[derive(Deserialize)]
struct FastIpcMessage<'a> {
    message_type: &'a str,
    windows: Vec<WindowEntry>,
    #[serde(default)]
    focus_index: Option<usize>,
}

/// Parse a raw IPC JSON payload into `(message_type, windows, focus_index)`.
///
/// Uses a fast zero-`Value` deserialization path for valid messages (critical for
/// 500-window payloads) and falls back to tolerant per-item parsing when a payload
/// contains malformed window entries or non-numeric `focus_index`.
pub fn parse_ipc_message(data: &[u8]) -> anyhow::Result<ParsedMessage> {
    if let Ok(fast) = serde_json::from_slice::<FastIpcMessage<'_>>(data) {
        let message_type = parse_message_type(fast.message_type)?;
        return Ok((message_type, fast.windows, fast.focus_index));
    }

    let raw: RawIpcMessage = serde_json::from_slice(data).with_context(|| {
        format!(
            "Failed to parse JSON ({} bytes): {}",
            data.len(),
            String::from_utf8_lossy(&data[..data.len().min(256)])
        )
    })?;

    let message_type_str = raw
        .message_type
        .as_ref()
        .and_then(Value::as_str)
        .context("message_type missing or not a string")?;
    let message_type = parse_message_type(message_type_str)?;

    if matches!(
        message_type,
        MessageType::CycleNext | MessageType::CyclePrev | MessageType::Commit | MessageType::Cancel
    ) {
        return Ok((message_type, Vec::new(), None));
    }

    let windows_val = raw.windows.context("windows field missing")?;
    let windows_array = windows_val
        .as_array()
        .context("windows field is not an array")?;

    let mut windows = Vec::with_capacity(windows_array.len());
    for item in windows_array {
        if let Some(obj) = item.as_object()
            && obj.values().all(Value::is_string)
            && let Ok(entry) = serde_json::from_value::<WindowEntry>(item.clone())
        {
            windows.push(entry);
        } else {
            log::warn!("Skipping malformed window entry: {item}");
        }
    }

    let focus_index = raw
        .focus_index
        .as_ref()
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    Ok((message_type, windows, focus_index))
}

fn parse_message_type(s: &str) -> anyhow::Result<MessageType> {
    match s {
        "client_focus" => Ok(MessageType::ClientFocus),
        "cycle_windows" => Ok(MessageType::CycleWindows),
        "cycle_next" => Ok(MessageType::CycleNext),
        "cycle_prev" => Ok(MessageType::CyclePrev),
        "commit" => Ok(MessageType::Commit),
        "cancel" => Ok(MessageType::Cancel),
        other => anyhow::bail!("MessageType {other} not known"),
    }
}

/// Incremental O(n) JSON frame detector so both EOF-signaling clients (like Qtile's
/// `libqtile.ipc.Client.async_send`) and non-EOF clients (that wait for a response
/// before closing) complete immediately without hanging or re-parsing on every chunk.
#[derive(Default)]
struct JsonFrameTracker {
    started: bool,
    depth: usize,
    in_string: bool,
    escape: bool,
    complete: bool,
    invalid_leading: bool,
}

impl JsonFrameTracker {
    fn feed(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if self.complete || self.invalid_leading {
                return;
            }
            if !self.started {
                if b.is_ascii_whitespace() {
                    continue;
                }
                if b == b'{' || b == b'[' {
                    self.started = true;
                    self.depth = 1;
                } else {
                    self.invalid_leading = true;
                }
                continue;
            }
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match b {
                b'"' => self.in_string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 0 {
                        self.complete = true;
                    }
                }
                _ => {}
            }
        }
    }

    fn is_ready(&self) -> bool {
        self.complete || self.invalid_leading
    }
}

struct PendingConn {
    seq: u64,
    stream: UnixStream,
    buf: Vec<u8>,
    tracker: JsonFrameTracker,
    created_at: Instant,
}

/// Non-blocking Unix socket IPC server designed for single-threaded `poll()` loops.
///
/// Assigns a strictly monotonic `seq` on `accept()` and processes completed messages
/// in acceptance order so rapid key presses are never dropped or reordered.
pub struct IpcServer {
    listener: UnixListener,
    socket_path: PathBuf,
    conns: Vec<PendingConn>,
    next_seq: u64,
}

impl IpcServer {
    pub fn bind(custom_socket_path: Option<&Path>) -> anyhow::Result<Self> {
        let socket_path = get_socket_path(custom_socket_path);
        if let Some(parent) = socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Err(e) = std::fs::remove_file(&socket_path)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        log::info!("Server listening on {socket_path:?}");
        Ok(Self {
            listener,
            socket_path,
            conns: Vec::new(),
            next_seq: 1,
        })
    }

    pub fn listener_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    pub fn client_fds(&self) -> impl Iterator<Item = RawFd> + '_ {
        self.conns.iter().map(|c| c.stream.as_raw_fd())
    }

    pub fn has_pending_conns(&self) -> bool {
        !self.conns.is_empty()
    }

    /// Accept all currently queued connections and drain readable data from all active
    /// connections, returning parsed `(seq, Response)` pairs sorted by `seq`.
    pub fn poll_messages(&mut self) -> Vec<(u64, Response)> {
        self.accept_all();
        self.drain_conns()
    }

    fn accept_all(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Err(e) = stream.set_nonblocking(true) {
                        log::error!("Failed to set IPC stream nonblocking: {e}");
                        continue;
                    }
                    if self.conns.len() >= MAX_PENDING_CONNS {
                        log::warn!("Too many concurrent IPC connections; dropping oldest");
                        self.conns.remove(0);
                    }
                    let seq = self.next_seq;
                    self.next_seq += 1;
                    self.conns.push(PendingConn {
                        seq,
                        stream,
                        buf: Vec::with_capacity(4096),
                        tracker: JsonFrameTracker::default(),
                        created_at: Instant::now(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    log::error!("Error accepting IPC connection: {e}");
                    break;
                }
            }
        }
    }

    fn drain_conns(&mut self) -> Vec<(u64, Response)> {
        let mut ready = Vec::new();
        let mut chunk = [0u8; 16384];
        let mut idx = 0;

        let now = Instant::now();
        while idx < self.conns.len() {
            if now.saturating_duration_since(self.conns[idx].created_at) > PENDING_CONN_TIMEOUT {
                log::warn!(
                    "Dropping stalled IPC connection (seq={})",
                    self.conns[idx].seq
                );
                self.conns.remove(idx);
                continue;
            }
            let mut finished = false;
            let mut failed = false;

            loop {
                match self.conns[idx].stream.read(&mut chunk) {
                    Ok(0) => {
                        finished = true;
                        break;
                    }
                    Ok(n) => {
                        let conn = &mut self.conns[idx];
                        if conn.buf.len() + n > MAX_IPC_PAYLOAD_BYTES {
                            log::error!(
                                "IPC payload exceeded {} bytes limit; dropping connection",
                                MAX_IPC_PAYLOAD_BYTES
                            );
                            failed = true;
                            break;
                        }
                        conn.buf.extend_from_slice(&chunk[..n]);
                        conn.tracker.feed(&chunk[..n]);
                        if conn.tracker.is_ready() {
                            finished = true;
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        log::error!("Error reading IPC stream: {e}");
                        failed = true;
                        break;
                    }
                }
            }

            if failed {
                self.conns.swap_remove(idx);
                continue;
            }

            if finished {
                let mut conn = self.conns.remove(idx);
                if conn.buf.is_empty() {
                    continue;
                }
                match parse_ipc_message(&conn.buf) {
                    Ok((message_type, windows, focus_index)) => {
                        let ack = json!({"message": "success"}).to_string();
                        let _ = conn.stream.write_all(ack.as_bytes());
                        let _ = conn.stream.shutdown(std::net::Shutdown::Both);
                        ready.push((
                            conn.seq,
                            Response {
                                message_type,
                                windows,
                                focus_index,
                            },
                        ));
                    }
                    Err(e) => {
                        log::error!("Error handling connection: {e}");
                        let _ = conn.stream.shutdown(std::net::Shutdown::Both);
                    }
                }
                continue;
            }

            idx += 1;
        }

        ready.sort_by_key(|(seq, _)| *seq);
        ready
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(json: &str) -> ParsedMessage {
        parse_ipc_message(json.as_bytes()).expect("parse failed")
    }

    fn err(json: &str) -> String {
        parse_ipc_message(json.as_bytes()).unwrap_err().to_string()
    }

    #[test]
    fn parses_cycle_windows_message() {
        let json = r#"{"message_type":"cycle_windows","windows":[{"id":"1","name":"Firefox","class":"firefox","group_name":"www","group_label":""}]}"#;
        let (mt, wins, fi) = msg(json);
        assert_eq!(mt, MessageType::CycleWindows);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].name, "Firefox");
        assert_eq!(fi, None);
    }

    #[test]
    fn parses_client_focus_message() {
        let json = r#"{"message_type":"client_focus","windows":[]}"#;
        let (mt, wins, _) = msg(json);
        assert_eq!(mt, MessageType::ClientFocus);
        assert!(wins.is_empty());
    }

    #[test]
    fn parses_focus_index() {
        let json = r#"{"message_type":"cycle_windows","windows":[],"focus_index":2}"#;
        let (_, _, fi) = msg(json);
        assert_eq!(fi, Some(2));
    }

    #[test]
    fn missing_message_type_returns_error() {
        let e = err(r#"{"windows":[]}"#);
        assert!(e.contains("message_type"), "got: {e}");
    }

    #[test]
    fn unknown_message_type_returns_error() {
        let e = err(r#"{"message_type":"something_else","windows":[]}"#);
        assert!(e.contains("not known"), "got: {e}");
    }

    #[test]
    fn missing_windows_field_returns_error() {
        let e = err(r#"{"message_type":"cycle_windows"}"#);
        assert!(e.contains("windows"), "got: {e}");
    }

    #[test]
    fn malformed_window_entries_are_skipped() {
        let json =
            r#"{"message_type":"cycle_windows","windows":[{"id":"1","name":"Term"},{"id":99}]}"#;
        let (_, wins, _) = msg(json);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].id, "1");
    }

    #[test]
    fn parses_multiple_window_entries() {
        let json = r#"{"message_type":"cycle_windows","windows":[
            {"id":"1","name":"A","class":"a","group_name":"www","group_label":"l1"},
            {"id":"2","name":"B","class":"b","group_name":"coding","group_label":"l2"},
            {"id":"3","name":"C","class":"c","group_name":"media","group_label":"l3"}
        ]}"#;
        let (_, wins, _) = msg(json);
        assert_eq!(wins.len(), 3);
        assert_eq!(wins[1].class, "b");
    }

    #[test]
    fn focus_index_zero_is_some_zero() {
        let json = r#"{"message_type":"cycle_windows","windows":[],"focus_index":0}"#;
        let (_, _, fi) = msg(json);
        assert_eq!(fi, Some(0));
    }

    #[test]
    fn windows_field_not_array_returns_error() {
        let e = err(r#"{"message_type":"cycle_windows","windows":"oops"}"#);
        assert!(e.contains("not an array"), "got: {e}");
    }

    #[test]
    fn empty_windows_array_is_valid() {
        let json = r#"{"message_type":"cycle_windows","windows":[]}"#;
        let (mt, wins, _) = msg(json);
        assert_eq!(mt, MessageType::CycleWindows);
        assert!(wins.is_empty());
    }

    #[test]
    fn all_window_fields_present() {
        let json = r#"{"message_type":"cycle_windows","windows":[
            {"id":"42","name":"Term","class":"alacritty","group_name":"coding","group_label":"\ue795"}
        ]}"#;
        let (_, wins, _) = msg(json);
        let w = &wins[0];
        assert_eq!(w.id, "42");
        assert_eq!(w.name, "Term");
        assert_eq!(w.class, "alacritty");
        assert_eq!(w.group_name, "coding");
        assert_eq!(w.group_label, "\u{e795}");
    }

    #[test]
    fn invalid_json_returns_error() {
        assert!(parse_ipc_message(b"not json at all").is_err());
    }

    #[test]
    fn empty_input_returns_error() {
        assert!(parse_ipc_message(b"").is_err());
    }

    #[test]
    fn message_type_not_string_returns_error() {
        let e = err(r#"{"message_type":42,"windows":[]}"#);
        assert!(e.contains("message_type"), "got: {e}");
    }

    #[test]
    fn extra_unknown_top_level_fields_ignored() {
        let json =
            r#"{"message_type":"client_focus","windows":[],"extra":"ignored","another":123}"#;
        let (mt, wins, _) = msg(json);
        assert_eq!(mt, MessageType::ClientFocus);
        assert!(wins.is_empty());
    }

    #[test]
    fn focus_index_invalid_type_becomes_none() {
        let json = r#"{"message_type":"cycle_windows","windows":[],"focus_index":"nope"}"#;
        let (_, _, fi) = msg(json);
        assert_eq!(fi, None);
    }

    #[test]
    fn all_window_entries_malformed_yields_empty_vec() {
        let json = r#"{"message_type":"cycle_windows","windows":[1,2,3]}"#;
        let (_, wins, _) = msg(json);
        assert!(wins.is_empty());
    }

    #[test]
    fn empty_message_type_string_returns_error() {
        let e = err(r#"{"message_type":"","windows":[]}"#);
        assert!(e.contains("not known"), "got: {e}");
    }

    #[test]
    fn message_type_null_returns_error() {
        let e = err(r#"{"message_type":null,"windows":[]}"#);
        assert!(e.contains("message_type"), "got: {e}");
    }

    #[test]
    fn whitespace_only_input_returns_error() {
        assert!(parse_ipc_message(b"   \n\t  ").is_err());
    }

    #[test]
    fn top_level_array_returns_error() {
        assert!(parse_ipc_message(b"[1,2,3]").is_err());
    }

    #[test]
    fn frame_tracker_handles_escaped_braces_in_strings_and_split_chunks() {
        let payload =
            br#"{"message_type":"cycle_windows","windows":[{"id":"1","name":"foo \"}\" bar"}]}"#;
        let mut tracker = JsonFrameTracker::default();
        for chunk in payload.chunks(7) {
            assert!(!tracker.is_ready());
            tracker.feed(chunk);
        }
        assert!(tracker.is_ready());
    }

    #[test]
    fn parses_lightweight_trigger_messages_without_windows_field() {
        for (wire, expected) in [
            ("cycle_next", MessageType::CycleNext),
            ("cycle_prev", MessageType::CyclePrev),
            ("commit", MessageType::Commit),
            ("cancel", MessageType::Cancel),
        ] {
            let json = format!(r#"{{"message_type":"{wire}"}}"#);
            let (mt, wins, fi) = msg(&json);
            assert_eq!(mt, expected);
            assert!(wins.is_empty());
            assert_eq!(fi, None);
        }
    }

    #[test]
    fn send_trigger_validates_ack_and_rejects_empty_or_error_reply() {
        let sock = std::env::temp_dir().join(format!(
            "qalttab_trigger_ack_test_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let srv = std::thread::spawn(move || {
            let mut req = Vec::new();
            // 1. Silent close -> must error.
            let (mut s1, _) = listener.accept().unwrap();
            req.clear();
            let _ = s1.read_to_end(&mut req);
            drop(s1);
            // 2. Non-success reply -> must error.
            let (mut s2, _) = listener.accept().unwrap();
            req.clear();
            let _ = s2.read_to_end(&mut req);
            let _ = s2.write_all(br#"{"message":"error"}"#);
            let _ = s2.shutdown(std::net::Shutdown::Both);
            // 3. Valid success ack -> must succeed.
            let (mut s3, _) = listener.accept().unwrap();
            req.clear();
            let _ = s3.read_to_end(&mut req);
            let _ = s3.write_all(br#"{"message":"success"}"#);
            let _ = s3.shutdown(std::net::Shutdown::Both);
        });

        assert!(send_trigger(&sock, "cycle_next").is_err());
        assert!(send_trigger(&sock, "cycle_next").is_err());
        assert!(send_trigger(&sock, "cycle_next").is_ok());

        srv.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }
}
