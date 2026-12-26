use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use qalttab::ipc::IpcServer;
use qalttab::ui::{MessageType, Response};
use serde_json::json;

fn temp_sock(name: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("qalttab_test_{}_{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn spawn_test_server(
    path: PathBuf,
) -> (
    mpsc::Receiver<(u64, Response)>,
    Arc<AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let mut server = IpcServer::bind(Some(&path)).expect("bind ipc server");
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);

    let handle = std::thread::spawn(move || {
        while !stop_clone.load(Ordering::Relaxed) {
            for msg in server.poll_messages() {
                if tx.send(msg).is_err() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    });

    (rx, stop, handle)
}

fn send_payload(path: &PathBuf, payload: &[u8], shutdown_write: bool) -> String {
    let mut stream = UnixStream::connect(path).expect("connect ipc");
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

#[test]
fn server_handles_client_focus() {
    let path = temp_sock("focus");
    let (rx, stop, handle) = spawn_test_server(path.clone());

    let raw =
        serde_json::to_vec(&json!({ "message_type": "client_focus", "windows": [] })).unwrap();
    // Non-EOF client (waits for reply without calling shutdown).
    let resp = send_payload(&path, &raw, false);
    assert!(resp.contains("success"), "got: {resp}");

    let (_seq, msg) = rx.recv_timeout(Duration::from_secs(1)).expect("no event");
    assert_eq!(msg.message_type, MessageType::ClientFocus);

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn server_handles_cycle_windows() {
    let path = temp_sock("cycle");
    let (rx, stop, handle) = spawn_test_server(path.clone());

    let raw =
        serde_json::to_vec(&json!({ "message_type": "cycle_windows", "windows": [] })).unwrap();
    let resp = send_payload(&path, &raw, true);
    assert!(resp.contains("success"), "got: {resp}");

    let (_seq, msg) = rx.recv_timeout(Duration::from_secs(1)).expect("no event");
    assert_eq!(msg.message_type, MessageType::CycleWindows);

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn server_handles_500_windows_over_60kb_both_eof_and_non_eof() {
    let path = temp_sock("500wins");
    let (rx, stop, handle) = spawn_test_server(path.clone());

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
        let resp = send_payload(&path, &raw, shutdown_write);
        assert!(
            resp.contains("success"),
            "shutdown_write={shutdown_write} failed: {resp}"
        );
        let (_seq, msg) = rx.recv_timeout(Duration::from_secs(2)).expect("no event");
        assert_eq!(msg.message_type, MessageType::CycleWindows);
        assert_eq!(msg.windows.len(), 500);
        assert_eq!(msg.focus_index, Some(345));
        assert_eq!(msg.windows[499].id, "599");
    }

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn server_handles_rapid_sequential_messages_without_loss_or_reordering() {
    let path = temp_sock("seq");
    let (rx, stop, handle) = spawn_test_server(path.clone());

    let count = 25usize;
    let started = Instant::now();
    for i in 0..count {
        let raw = serde_json::to_vec(&json!({
            "message_type": "cycle_windows",
            "focus_index": i,
            "windows": [{ "id": i.to_string(), "name": format!("W{i}"), "class": "kitty" }]
        }))
        .unwrap();
        let resp = send_payload(&path, &raw, true);
        assert!(resp.contains("success"), "msg {i} failed: {resp}");
    }

    let mut prev_seq = 0u64;
    for i in 0..count {
        let (seq, msg) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("missing rapid message");
        assert!(seq > prev_seq, "sequence must strictly increase");
        prev_seq = seq;
        assert_eq!(msg.focus_index, Some(i));
    }
    assert!(started.elapsed() < Duration::from_secs(2));

    stop.store(true, Ordering::Relaxed);
    handle.join().unwrap();
}
