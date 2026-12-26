use std::sync::Mutex;
use std::time::{Duration, Instant};

use qalttab::ipc::parse_ipc_message;
use qalttab::state::{SwitcherAction, SwitcherState};
use qalttab::ui::{AppEvent, MessageType, QtileClientTrait, Response, execute_qtile_action};
use serde_json::json;

#[test]
fn cycle_windows_event_carries_correct_data() {
    let payload = json!({
        "message_type": "cycle_windows",
        "windows": [
            { "id": "1", "name": "win1", "class": "test", "group_name": "g1", "group_label": "L1" },
            { "id": "2", "name": "win2", "class": "test", "group_name": "g1", "group_label": "L1" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&payload).unwrap()).unwrap();
    let event = AppEvent::UnixSocketMsg {
        seq: 1,
        response: Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
    };

    if let AppEvent::UnixSocketMsg { response: r, .. } = event {
        assert_eq!(r.message_type, MessageType::CycleWindows);
        assert_eq!(r.windows.len(), 2);
        assert_eq!(r.windows[0].get("id").unwrap(), "1");
    } else {
        panic!("expected UnixSocketMsg");
    }
}

#[test]
fn client_focus_event_carries_correct_data() {
    let payload = json!({
        "message_type": "client_focus",
        "windows": [
            { "id": "1", "name": "win1", "class": "test", "group_name": "g1", "group_label": "L1" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&payload).unwrap()).unwrap();
    let event = AppEvent::UnixSocketMsg {
        seq: 1,
        response: Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
    };

    if let AppEvent::UnixSocketMsg { response: r, .. } = event {
        assert_eq!(r.message_type, MessageType::ClientFocus);
        assert_eq!(r.windows.len(), 1);
    } else {
        panic!("expected UnixSocketMsg");
    }
}

#[test]
fn focus_index_is_propagated() {
    let payload = json!({
        "message_type": "cycle_windows",
        "windows": [
            { "id": "1", "name": "w1" },
            { "id": "2", "name": "w2" },
        ],
        "focus_index": 1
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&payload).unwrap()).unwrap();
    assert_eq!(mt, MessageType::CycleWindows);
    assert_eq!(wins.len(), 2);
    assert_eq!(fi, Some(1));
}

type RecordedQtileCall = (Option<String>, Option<Vec<String>>);

#[derive(Default)]
struct RecordingQtile {
    calls: Mutex<Vec<RecordedQtileCall>>,
}

impl QtileClientTrait for RecordingQtile {
    fn call(
        &self,
        _object: Option<Vec<String>>,
        function: Option<String>,
        args: Option<Vec<String>>,
    ) -> anyhow::Result<serde_json::Value> {
        self.calls.lock().unwrap().push((function, args));
        Ok(serde_json::Value::Null)
    }
}

#[test]
fn e2e_window_closing_while_list_is_open_focuses_right_window() {
    let mut state = SwitcherState::new();
    let qtile = RecordingQtile::default();
    let t0 = Instant::now();

    // User opens switcher with 4 windows and tabs to window "30" (index 2).
    let open_payload = json!({
        "message_type": "cycle_windows",
        "focus_index": 2,
        "windows": [
            { "id": "10", "name": "Term", "class": "kitty", "group_name": "1", "group_label": "1" },
            { "id": "20", "name": "Browser", "class": "firefox", "group_name": "1", "group_label": "1" },
            { "id": "30", "name": "Editor", "class": "code", "group_name": "2", "group_label": "2" },
            { "id": "40", "name": "Chat", "class": "discord", "group_name": "3", "group_label": "3" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&open_payload).unwrap()).unwrap();
    let actions = state.on_ipc_message(
        1,
        Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
        t0,
    );
    assert_eq!(actions, vec![SwitcherAction::Redraw]);

    // While switcher is open, window "20" closes and Qtile sends client_focus without "20".
    let closed_payload = json!({
        "message_type": "client_focus",
        "windows": [
            { "id": "10", "name": "Term", "class": "kitty", "group_name": "1", "group_label": "1" },
            { "id": "30", "name": "Editor", "class": "code", "group_name": "2", "group_label": "2" },
            { "id": "40", "name": "Chat", "class": "discord", "group_name": "3", "group_label": "3" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&closed_payload).unwrap()).unwrap();
    let actions = state.on_ipc_message(
        2,
        Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
        t0 + Duration::from_millis(10),
    );
    assert_eq!(actions, vec![SwitcherAction::Redraw]);
    assert!(state.is_visible);
    assert_eq!(state.selected_wid.as_deref(), Some("30"));
    assert_eq!(state.focus_index, 1);

    // User releases Alt -> must hide, fire alt_release, and explicitly focus "30" (with fallbacks).
    let actions = state.on_alt_released(t0 + Duration::from_millis(20));
    assert!(!state.is_visible);
    assert_eq!(actions[0], SwitcherAction::Hide);
    for act in &actions {
        execute_qtile_action(&qtile, act);
    }

    let calls = qtile.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0.as_deref(), Some("fire_user_hook"));
    assert_eq!(calls[1].0.as_deref(), Some("eval"));
    let eval_code = &calls[1].1.as_ref().unwrap()[0];
    assert!(
        eval_code.contains("[30, 40, 10]"),
        "unexpected eval: {eval_code}"
    );
}

#[test]
fn e2e_500_windows_rapid_tabs_never_lose_press() {
    let mut state = SwitcherState::new();
    let t0 = Instant::now();
    let windows_json: Vec<_> = (0..500)
        .map(|i| {
            json!({
                "id": (1000 + i).to_string(),
                "name": format!("Window #{i}"),
                "class": "firefox",
                "group_name": "www",
                "group_label": "W"
            })
        })
        .collect();

    for press in 1..=50usize {
        let payload = json!({
            "message_type": "cycle_windows",
            "focus_index": press,
            "windows": windows_json
        });
        let raw = serde_json::to_vec(&payload).unwrap();
        assert!(raw.len() > 40_000, "500-window payload must exceed 8 KiB");
        let (mt, wins, fi) = parse_ipc_message(&raw).unwrap();
        let actions = state.on_ipc_message(
            press as u64,
            Response {
                message_type: mt,
                windows: wins,
                focus_index: fi,
            },
            t0 + Duration::from_millis(press as u64),
        );
        assert_eq!(actions, vec![SwitcherAction::Redraw]);
        assert_eq!(state.focus_index, press);
        assert_eq!(
            state.selected_wid.as_deref(),
            Some(format!("{}", 1000 + press).as_str())
        );
    }
}

#[test]
fn e2e_selected_window_closes_and_click_resets_hook() {
    let mut state = SwitcherState::new();
    let qtile = RecordingQtile::default();
    let t0 = Instant::now();

    let open_payload = json!({
        "message_type": "cycle_windows",
        "focus_index": 1,
        "windows": [
            { "id": "10", "name": "Term", "class": "kitty" },
            { "id": "20", "name": "Browser", "class": "firefox" },
            { "id": "30", "name": "Editor", "class": "code" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&open_payload).unwrap()).unwrap();
    state.on_ipc_message(
        1,
        Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
        t0,
    );

    // Selected window "20" closes while switcher is open.
    let closed_payload = json!({
        "message_type": "client_focus",
        "windows": [
            { "id": "10", "name": "Term", "class": "kitty" },
            { "id": "30", "name": "Editor", "class": "code" }
        ]
    });
    let (mt, wins, fi) = parse_ipc_message(&serde_json::to_vec(&closed_payload).unwrap()).unwrap();
    let actions = state.on_ipc_message(
        2,
        Response {
            message_type: mt,
            windows: wins,
            focus_index: fi,
        },
        t0 + Duration::from_millis(5),
    );
    assert_eq!(actions, vec![SwitcherAction::Redraw]);
    assert_eq!(state.selected_wid.as_deref(), Some("30"));

    // Left-clicking card 0 ("10") hides, resets Qtile hook, and focuses "10" with "30" fallback.
    let click_actions = state.on_click_card(0);
    assert!(!state.is_visible);
    for act in &click_actions {
        execute_qtile_action(&qtile, act);
    }
    let calls = qtile.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0.as_deref(), Some("fire_user_hook"));
    let eval_code = &calls[1].1.as_ref().unwrap()[0];
    assert!(
        eval_code.contains("[10, 30]"),
        "unexpected eval: {eval_code}"
    );
}
