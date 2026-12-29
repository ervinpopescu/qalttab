use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use qalttab::ipc::IpcServer;
use qalttab::ui::{MessageType, Response};
use serde_json::json;

struct TestServer {
    path: PathBuf,
    responses: mpsc::Receiver<(u64, Response)>,
    stop: mpsc::Sender<()>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("qalttab_test_{}_{name}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut server = IpcServer::bind(Some(&path)).expect("bind ipc server");
        let (tx, responses) = mpsc::channel();
        let (stop, worker_stop) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            while worker_stop.recv_timeout(Duration::from_millis(1))
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                for msg in server.poll_messages() {
                    if tx.send(msg).is_err() {
                        return;
                    }
                }
            }
        });

        Self {
            path,
            responses,
            stop,
            worker: Some(worker),
        }
    }

    fn send_payload(&self, payload: &[u8], shutdown_write: bool) -> String {
        let mut stream = UnixStream::connect(&self.path).expect("connect ipc");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(payload).expect("write payload");
        if shutdown_write {
            stream.shutdown(Shutdown::Write).expect("shutdown write");
        }
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp);
        String::from_utf8_lossy(&resp).into_owned()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Err(panic) = self.worker.take().unwrap().join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

#[test]
fn server_handles_client_focus() {
    let server = TestServer::start("focus");

    let raw =
        serde_json::to_vec(&json!({ "message_type": "client_focus", "windows": [] })).unwrap();
    // Non-EOF client (waits for reply without calling shutdown).
    let resp = server.send_payload(&raw, false);
    assert!(resp.contains("success"), "got: {resp}");

    let (_seq, msg) = server
        .responses
        .recv_timeout(Duration::from_secs(1))
        .expect("no event");
    assert_eq!(msg.message_type, MessageType::ClientFocus);
}

#[test]
fn server_handles_cycle_windows() {
    let server = TestServer::start("cycle");

    let raw =
        serde_json::to_vec(&json!({ "message_type": "cycle_windows", "windows": [] })).unwrap();
    let resp = server.send_payload(&raw, true);
    assert!(resp.contains("success"), "got: {resp}");

    let (_seq, msg) = server
        .responses
        .recv_timeout(Duration::from_secs(1))
        .expect("no event");
    assert_eq!(msg.message_type, MessageType::CycleWindows);
}

#[test]
fn server_handles_500_windows_over_60kb_both_eof_and_non_eof() {
    let server = TestServer::start("500wins");

    let wins: Vec<_> = (0..500)
        .map(|i| {
            json!({
                "id": (100 + i).to_string(),
                "name": format!("Mozilla Firefox - Tab #{i} with a realistic long title"),
                "class": "firefox",
                "group_name": "www",
                "group_label": "\u{f269}"
            })
        })
        .collect();
    let raw = serde_json::to_vec(&json!({
        "message_type": "cycle_windows",
        "focus_index": 345,
        "windows": wins
    }))
    .unwrap();
    assert!(
        raw.len() > 60_000,
        "expected >60 KiB payload, got {}",
        raw.len()
    );

    for shutdown_write in [true, false] {
        let resp = server.send_payload(&raw, shutdown_write);
        assert!(
            resp.contains("success"),
            "shutdown_write={shutdown_write} failed: {resp}"
        );
        let (_seq, msg) = server
            .responses
            .recv_timeout(Duration::from_secs(2))
            .expect("no event");
        assert_eq!(msg.message_type, MessageType::CycleWindows);
        assert_eq!(msg.windows.len(), 500);
        assert_eq!(msg.focus_index, Some(345));
        assert_eq!(msg.windows[499].id, "599");
    }
}

#[test]
fn server_handles_rapid_sequential_messages_without_loss_or_reordering() {
    let server = TestServer::start("seq");

    let count = 25usize;
    let started = Instant::now();
    for i in 0..count {
        let raw = serde_json::to_vec(&json!({
            "message_type": "cycle_windows",
            "focus_index": i,
            "windows": [{ "id": i.to_string(), "name": format!("W{i}"), "class": "kitty" }]
        }))
        .unwrap();
        let resp = server.send_payload(&raw, true);
        assert!(resp.contains("success"), "msg {i} failed: {resp}");
    }

    let mut prev_seq = 0u64;
    for i in 0..count {
        let (seq, msg) = server
            .responses
            .recv_timeout(Duration::from_secs(2))
            .expect("missing rapid message");
        assert!(seq > prev_seq, "sequence must strictly increase");
        prev_seq = seq;
        assert_eq!(msg.focus_index, Some(i));
    }
    assert!(started.elapsed() < Duration::from_secs(2));
}
