use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use qalttab::ipc::{IpcServer, send_trigger};
use qalttab::qtile_rs::{QtileRsClient, QtileRsSubscriber, SharedMruState};
use qalttab::state::{MessageType, SwitcherAction, SwitcherState, WindowEntry};
use qalttab::ui::{QtileRsBackend, WmBackend};
use serde_json::{Value, json};

fn temp_sock(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("qalttab_e2e_{}_{name}.sock", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

#[test]
fn qtile_rs_full_protocol_cycle_events_focus_and_kill() {
    let qtile_sock = temp_sock("qtile_rs");
    let ctrl_sock = temp_sock("ctrl");

    let listener = UnixListener::bind(&qtile_sock).unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let recorded_cmds = Arc::new(Mutex::new(Vec::<Value>::new()));
    let recorded_c = Arc::clone(&recorded_cmds);
    let (push_ev_tx, push_ev_rx) = mpsc::channel::<String>();
    let push_ev_rx = Arc::new(Mutex::new(push_ev_rx));

    // Mock qtile-rs server speaking [selectors, name, args, kwargs, lifted] + NDJSON subscribe.
    let server = std::thread::spawn(move || {
        let mut windows = vec![
            json!({"id": 10, "name": "Ghostty", "wm_class": ["ghostty", "Ghostty"], "group": "1", "focused": true}),
            json!({"id": 20, "name": "Safari", "wm_class": "com.apple.Safari", "group": "2"}),
            json!({"id": 30, "name": "Editor", "wm_class": "Code", "group": "1"}),
        ];

        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut req = Vec::new();
                    let _ = stream.read_to_end(&mut req);
                    let parsed: Value = serde_json::from_slice(&req).unwrap();
                    recorded_c.lock().unwrap().push(parsed.clone());

                    let selectors = parsed[0].as_array().cloned().unwrap_or_default();
                    let name = parsed[1].as_str().unwrap_or("");
                    match name {
                        "groups" => {
                            let body = json!([0, {"1": {"label": "Dev"}, "2": {"label": "Web"}}])
                                .to_string();
                            let _ = stream.write_all(body.as_bytes());
                        }
                        "windows" => {
                            let body = json!([0, windows]).to_string();
                            let _ = stream.write_all(body.as_bytes());
                        }
                        "subscribe" => {
                            let _ = stream.write_all(b"[0, \"subscribed\"]\n");
                            let _ = stream.flush();
                            let stop_sub = Arc::clone(&stop_c);
                            let rx = Arc::clone(&push_ev_rx);
                            std::thread::spawn(move || {
                                while !stop_sub.load(Ordering::Relaxed) {
                                    let next =
                                        rx.lock().unwrap().recv_timeout(Duration::from_millis(20));
                                    if let Ok(line) = next
                                        && (stream.write_all(line.as_bytes()).is_err()
                                            || stream.flush().is_err())
                                    {
                                        break;
                                    }
                                }
                            });
                        }
                        "toscreen" | "focus" | "bring_to_front" => {
                            let _ = stream.write_all(b"[0, null]");
                        }
                        "kill" => {
                            if let Some(wid) = selectors
                                .first()
                                .and_then(|s| s.get(1))
                                .and_then(Value::as_u64)
                            {
                                windows.retain(|w| w["id"].as_u64() != Some(wid));
                            }
                            let _ = stream.write_all(b"[0, null]");
                        }
                        _ => {
                            let _ = stream.write_all(b"[1, \"unknown\"]");
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let client = QtileRsClient::new(qtile_sock.clone());
    let mru = Arc::new(SharedMruState::new());
    let backend = QtileRsBackend::new(client.clone(), Arc::clone(&mru));
    let (mru_tx, mru_rx) = mpsc::channel::<Vec<WindowEntry>>();
    let subscriber = QtileRsSubscriber::spawn(client, Arc::clone(&mru), move |wins| {
        let _ = mru_tx.send(wins);
    });

    // Wait for initial snapshot.
    let initial = mru_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("initial snapshot");
    assert_eq!(initial.len(), 3);
    assert_eq!(initial[0].id, "10");

    // Push client_managed + client_focus + client_killed over subscribe.
    push_ev_tx
        .send(
            "{\"sequence\":1,\"event\":\"client_managed\",\"window_id\":40,\"name\":\"Notes\",\"wm_class\":\"Notes\",\"group\":\"2\"}\n"
                .into(),
        )
        .unwrap();
    let after_manage = mru_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client_managed update");
    assert_eq!(after_manage.len(), 4);

    push_ev_tx
        .send("{\"sequence\":2,\"event\":\"client_focus\",\"window_id\":20}\n".into())
        .unwrap();
    let after_focus = mru_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client_focus update");
    assert_eq!(after_focus[0].id, "20");

    // Drive lightweight CLI trigger protocol over local control socket.
    let mut ctrl = IpcServer::bind(Some(&ctrl_sock)).unwrap();
    let mut state = SwitcherState::new();
    let now = Instant::now();

    let sock_for_trigger = ctrl_sock.clone();
    let trig = std::thread::spawn(move || {
        send_trigger(&sock_for_trigger, "cycle_next").unwrap();
    });
    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while received.is_empty() && Instant::now() < deadline {
        received = ctrl.poll_messages();
        std::thread::sleep(Duration::from_millis(5));
    }
    trig.join().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].1.message_type, MessageType::CycleNext);

    let snap = mru.windows();
    let actions = state.on_cycle_delta(1, Some(&snap), now);
    assert_eq!(actions, vec![SwitcherAction::Redraw]);
    assert_eq!(state.selected_wid.as_deref(), Some("10"));

    // Kill window 30 while switcher is open; selection stays glued to 10.
    push_ev_tx
        .send("{\"sequence\":3,\"event\":\"client_killed\",\"window_id\":30}\n".into())
        .unwrap();
    let after_kill = mru_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("client_killed update");
    let reconcile_actions = state.on_mru_update(&after_kill);
    assert_eq!(reconcile_actions, vec![SwitcherAction::Redraw]);
    assert_eq!(state.selected_wid.as_deref(), Some("10"));

    // Commit selection and verify group.toscreen + window.focus.
    let commit_actions = state.on_alt_released(now + Duration::from_millis(50));
    assert_eq!(commit_actions[0], SwitcherAction::Hide);
    if let SwitcherAction::CommitSelection {
        candidate_wids,
        override_focus,
    } = &commit_actions[1]
    {
        backend.commit_selection(candidate_wids, *override_focus);
    } else {
        panic!("expected CommitSelection");
    }

    // Middle-click kill sends window.kill.
    backend.close_window("40");

    drop(subscriber);
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    let _ = std::fs::remove_file(&qtile_sock);
    let _ = std::fs::remove_file(&ctrl_sock);

    let cmds = recorded_cmds.lock().unwrap();
    assert!(
        cmds.iter()
            .any(|c| c[0] == json!([["group", "1"]]) && c[1] == "toscreen")
    );
    assert!(
        cmds.iter()
            .any(|c| c[0] == json!([["window", 10]]) && c[1] == "focus")
    );
    assert!(
        cmds.iter()
            .any(|c| c[0] == json!([["window", 40]]) && c[1] == "kill")
    );
    assert!(
        cmds.iter()
            .all(|c| c[1] != "eval" && c[1] != "fire_user_hook")
    );
}
