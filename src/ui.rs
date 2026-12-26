use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::Instant;

use anyhow::{Context, bail};
use qtile_client_lib::utils::client::{CallResult, InteractiveCommandClient};

use crate::config::Config;
use crate::ipc::{IpcServer, get_socket_path};
use crate::qaltd::{AltKeyEvent, AltMonitor};
use crate::render::{CardRect, Renderer};
use crate::state::{SwitcherAction, SwitcherState};
use crate::wayland::{PointerEvent, WaylandOverlay};

pub use crate::render::truncate_window_name;
pub use crate::state::{AppEvent, MessageType, Response, WindowEntry};

/// Abstraction over the Qtile IPC client.
///
/// TODO(#186): once the framing protocol is stable, make this trait async.
pub trait QtileClientTrait: Send + Sync {
    fn call(
        &self,
        object: Option<Vec<String>>,
        function: Option<String>,
        args: Option<Vec<String>>,
    ) -> anyhow::Result<serde_json::Value>;
}

/// Production implementation using `InteractiveCommandClient` from qtile-cmd-client main.
pub struct IccQtileClient;

impl QtileClientTrait for IccQtileClient {
    fn call(
        &self,
        object: Option<Vec<String>>,
        function: Option<String>,
        args: Option<Vec<String>>,
    ) -> anyhow::Result<serde_json::Value> {
        match InteractiveCommandClient::call(object, function, args, false)? {
            CallResult::Value(v) => Ok(v),
            CallResult::Text(t) => Ok(serde_json::Value::String(t)),
        }
    }
}

#[derive(Debug)]
enum QtileCommand {
    CommitSelection {
        candidate_wids: Vec<String>,
        override_focus: bool,
    },
    FocusClicked {
        wid: String,
        fallback_wids: Vec<String>,
    },
    CloseWindow {
        wid: String,
    },
}

/// Build a safe Python expression for Qtile `eval` that focuses the first still-live
/// window in `candidate_wids`, guarding against `KeyError` if a window closed mid-switch.
pub fn build_safe_focus_eval(candidate_wids: &[String], only_if_different: bool) -> Option<String> {
    let parsed: Vec<u64> = candidate_wids
        .iter()
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if parsed.is_empty() {
        return None;
    }
    let list_literal = parsed
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if only_if_different {
        Some(format!(
            "for _wid in [{list_literal}]:\n\
             \t_w = self.windows_map.get(_wid)\n\
             \tif _w is not None and _w.group is not None:\n\
             \t\tif self.current_window is not _w:\n\
             \t\t\tself.current_screen.set_group(_w.group)\n\
             \t\t\t_w.group.focus(_w, warp=True)\n\
             \t\t\t_w.bring_to_front()\n\
             \t\tbreak"
        ))
    } else {
        Some(format!(
            "for _wid in [{list_literal}]:\n\
             \t_w = self.windows_map.get(_wid)\n\
             \tif _w is not None and _w.group is not None:\n\
             \t\tself.current_screen.set_group(_w.group)\n\
             \t\t_w.group.focus(_w, warp=True)\n\
             \t\t_w.bring_to_front()\n\
             \t\tbreak"
        ))
    }
}

/// Execute a single `SwitcherAction` Qtile side effect cleanly (also testable with mock client).
pub fn execute_qtile_action(qtile: &dyn QtileClientTrait, action: &SwitcherAction) {
    match action {
        SwitcherAction::CommitSelection {
            candidate_wids,
            override_focus,
        } => {
            // Always fire `alt_release` so Qtile's hook resets its internal `focus_index = 0`.
            if let Err(e) = qtile.call(
                Some(vec![]),
                Some("fire_user_hook".into()),
                Some(vec!["alt_release".into()]),
            ) {
                log::warn!("Qtile fire_user_hook(alt_release) failed: {e}");
            }
            // Verify and enforce the exact surviving selected window so closing a window
            // (including a silent floating window close) can never focus the wrong window.
            if let Some(expr) = build_safe_focus_eval(candidate_wids, !*override_focus)
                && let Err(e) = qtile.call(Some(vec![]), Some("eval".into()), Some(vec![expr]))
            {
                log::warn!("Qtile focus verification failed: {e}");
            }
        }
        SwitcherAction::FocusClicked { wid, fallback_wids } => {
            // Reset Qtile's hook `focus_index` so the next Alt+Tab starts cleanly,
            // then focus the clicked window (falling back if it just closed).
            if let Err(e) = qtile.call(
                Some(vec![]),
                Some("fire_user_hook".into()),
                Some(vec!["alt_release".into()]),
            ) {
                log::warn!("Qtile fire_user_hook(alt_release) failed: {e}");
            }
            let mut all = Vec::with_capacity(1 + fallback_wids.len());
            all.push(wid.clone());
            all.extend(fallback_wids.iter().cloned());
            if let Some(expr) = build_safe_focus_eval(&all, false)
                && let Err(e) = qtile.call(Some(vec![]), Some("eval".into()), Some(vec![expr]))
            {
                log::warn!("Qtile focus clicked window failed: {e}");
            }
        }
        SwitcherAction::CloseWindow { wid } => {
            if let Err(e) = qtile.call(
                Some(vec!["window".into(), wid.clone()]),
                Some("kill".into()),
                Some(vec![]),
            ) {
                log::warn!("Qtile kill window {wid} failed: {e}");
            }
        }
        SwitcherAction::Redraw | SwitcherAction::Hide => {}
    }
}

fn spawn_qtile_worker(qtile: Arc<dyn QtileClientTrait>) -> Sender<QtileCommand> {
    let (tx, rx) = mpsc::channel::<QtileCommand>();
    std::thread::Builder::new()
        .name("qtile-ipc".into())
        .spawn(move || {
            while let Ok(cmd) = rx.recv() {
                let action = match cmd {
                    QtileCommand::CommitSelection {
                        candidate_wids,
                        override_focus,
                    } => SwitcherAction::CommitSelection {
                        candidate_wids,
                        override_focus,
                    },
                    QtileCommand::FocusClicked { wid, fallback_wids } => {
                        SwitcherAction::FocusClicked { wid, fallback_wids }
                    }
                    QtileCommand::CloseWindow { wid } => SwitcherAction::CloseWindow { wid },
                };
                execute_qtile_action(qtile.as_ref(), &action);
            }
        })
        .expect("failed to spawn qtile-ipc worker thread");
    tx
}

/// Acquire an exclusive non-blocking `flock` next to the IPC socket as a fast,
/// exact single-instance guard (zero `/proc` scan).
fn acquire_instance_lock(socket_path: &Path) -> anyhow::Result<File> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock_os = socket_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_os);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("failed to open lock file {lock_path:?}"))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        bail!("qalttab already running");
    }
    Ok(file)
}

fn load_config() -> Config {
    match confy::load("qalttab", Some("config")) {
        Ok(cfg) => {
            log::debug!("Loaded config: {cfg:#?}");
            cfg
        }
        Err(e) => {
            log::debug!("Failed to load config, using defaults: {e}");
            Config::default()
        }
    }
}

pub fn run_ui() -> anyhow::Result<()> {
    let socket_path = get_socket_path(None);
    let _instance_lock = acquire_instance_lock(&socket_path)?;

    let config = load_config();
    let mut wayland = WaylandOverlay::connect()?;
    let mut ipc = IpcServer::bind(Some(&socket_path))?;
    let mut alt_monitor = AltMonitor::spawn();
    let qtile_tx = spawn_qtile_worker(Arc::new(IccQtileClient));

    let mut state = SwitcherState::new();
    let mut renderer = Renderer::new(config);
    renderer.set_output_bounds(wayland.state.output_size);
    let mut cards: Vec<CardRect> = Vec::new();
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(8);

    loop {
        // Prepare Wayland read guard before blocking in poll().
        let read_guard = match wayland.prepare_read()? {
            Some(g) => Some(g),
            None => {
                // Events were already queued; process them immediately without blocking.
                process_wayland_events(
                    &mut wayland,
                    &mut state,
                    &mut renderer,
                    &mut cards,
                    &qtile_tx,
                )?;
                continue;
            }
        };

        pollfds.clear();
        let wl_idx = pollfds.len();
        pollfds.push(libc::pollfd {
            fd: wayland.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });

        let ipc_listener_idx = pollfds.len();
        pollfds.push(libc::pollfd {
            fd: ipc.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });

        let ipc_clients_start = pollfds.len();
        for fd in ipc.client_fds() {
            pollfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let ipc_clients_end = pollfds.len();

        let alt_idx = alt_monitor.raw_fd().map(|fd| {
            let idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        let rc = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            drop(read_guard);
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("poll() failed");
        }

        // 1. Complete Wayland socket read (must run before dropping guard).
        let wl_revents = pollfds[wl_idx].revents;
        if (wl_revents & libc::POLLIN) != 0 {
            if let Some(guard) = read_guard
                && let Err(e) = guard.read()
                && !matches!(
                    e,
                    wayland_client::backend::WaylandError::Io(ref io_e)
                        if io_e.kind() == std::io::ErrorKind::WouldBlock
                )
            {
                return Err(e).context("Wayland display connection lost");
            }
            wayland.dispatch_pending()?;
            wayland.flush()?;
            renderer.set_output_bounds(wayland.state.output_size);
        } else {
            drop(read_guard);
            if (wl_revents & (libc::POLLERR | libc::POLLHUP)) != 0 {
                bail!("Wayland display hung up");
            }
        }

        // 2. Drain IPC messages FIRST so a final Tab press queued right before Alt release
        //    is always applied before AltReleased commits the selection.
        let ipc_ready = (pollfds[ipc_listener_idx].revents & libc::POLLIN) != 0
            || pollfds[ipc_clients_start..ipc_clients_end]
                .iter()
                .any(|p| p.revents != 0);
        if ipc_ready {
            let now = Instant::now();
            for (seq, response) in ipc.poll_messages() {
                let is_client_focus = response.message_type == MessageType::ClientFocus;
                let actions = state.on_ipc_message(seq, response, now);
                apply_actions(
                    &actions,
                    &state,
                    &mut renderer,
                    &mut wayland,
                    &mut cards,
                    &qtile_tx,
                )?;

                // Opportunistically pre-warm a couple of uncached icons on background
                // client_focus updates so the first Alt+Tab is already warm.
                if is_client_focus && !state.is_visible {
                    renderer
                        .icons
                        .prewarm(state.windows.iter().take(16).map(|w| w.class.as_str()), 2);
                }
            }
        }

        // 3. Process Alt key events from libinput.
        if let Some(idx) = alt_idx
            && pollfds[idx].revents != 0
        {
            // Drain any IPC message that arrived simultaneously before acting on Alt release.
            if ipc.has_pending_conns() {
                let now = Instant::now();
                for (seq, response) in ipc.poll_messages() {
                    let actions = state.on_ipc_message(seq, response, now);
                    apply_actions(
                        &actions,
                        &state,
                        &mut renderer,
                        &mut wayland,
                        &mut cards,
                        &qtile_tx,
                    )?;
                }
            }

            let now = Instant::now();
            for ev in alt_monitor.poll_events() {
                match ev {
                    AltKeyEvent::Pressed => state.on_alt_pressed(),
                    AltKeyEvent::Released => {
                        let actions = state.on_alt_released(now);
                        apply_actions(
                            &actions,
                            &state,
                            &mut renderer,
                            &mut wayland,
                            &mut cards,
                            &qtile_tx,
                        )?;
                    }
                }
            }
        }

        // 4. Process Wayland pointer / surface-closed events.
        process_wayland_events(
            &mut wayland,
            &mut state,
            &mut renderer,
            &mut cards,
            &qtile_tx,
        )?;
    }
}

fn process_wayland_events(
    wayland: &mut WaylandOverlay,
    state: &mut SwitcherState,
    renderer: &mut Renderer,
    cards: &mut Vec<CardRect>,
    qtile_tx: &Sender<QtileCommand>,
) -> anyhow::Result<()> {
    if wayland.state.surface_closed {
        wayland.state.surface_closed = false;
        state.is_visible = false;
        state.selected_wid = None;
        state.hovered_index = None;
        cards.clear();
        renderer.release_surface_memory();
    }

    if wayland.state.pointer_events.is_empty() {
        return Ok(());
    }
    let events = std::mem::take(&mut wayland.state.pointer_events);
    for ev in events {
        match ev {
            PointerEvent::Move(x, y) => {
                let hit = cards
                    .iter()
                    .find(|c| c.contains(x, y))
                    .map(|c| c.window_index);
                if state.on_hover(hit) {
                    apply_actions(
                        &[SwitcherAction::Redraw],
                        state,
                        renderer,
                        wayland,
                        cards,
                        qtile_tx,
                    )?;
                }
            }
            PointerEvent::Leave => {
                if state.on_hover(None) {
                    apply_actions(
                        &[SwitcherAction::Redraw],
                        state,
                        renderer,
                        wayland,
                        cards,
                        qtile_tx,
                    )?;
                }
            }
            PointerEvent::LeftClick(x, y) => {
                if let Some(win_idx) = cards
                    .iter()
                    .find(|c| c.contains(x, y))
                    .map(|c| c.window_index)
                {
                    let actions = state.on_click_card(win_idx);
                    apply_actions(&actions, state, renderer, wayland, cards, qtile_tx)?;
                }
            }
            PointerEvent::MiddleClick(x, y) => {
                if let Some(win_idx) = cards
                    .iter()
                    .find(|c| c.contains(x, y))
                    .map(|c| c.window_index)
                {
                    let actions = state.on_middle_click_card(win_idx);
                    apply_actions(&actions, state, renderer, wayland, cards, qtile_tx)?;
                }
            }
        }
    }
    Ok(())
}

fn apply_actions(
    actions: &[SwitcherAction],
    state: &SwitcherState,
    renderer: &mut Renderer,
    wayland: &mut WaylandOverlay,
    cards: &mut Vec<CardRect>,
    qtile_tx: &Sender<QtileCommand>,
) -> anyhow::Result<()> {
    for action in actions {
        match action {
            SwitcherAction::Redraw => {
                if let Some((plan, pixmap)) =
                    renderer.render(&state.windows, state.focus_index, state.hovered_index)
                {
                    *cards = plan.cards;
                    wayland.present(pixmap)?;
                }
            }
            SwitcherAction::Hide => {
                wayland.hide()?;
                cards.clear();
                renderer.release_surface_memory();
            }
            SwitcherAction::CommitSelection {
                candidate_wids,
                override_focus,
            } => {
                let _ = qtile_tx.send(QtileCommand::CommitSelection {
                    candidate_wids: candidate_wids.clone(),
                    override_focus: *override_focus,
                });
            }
            SwitcherAction::FocusClicked { wid, fallback_wids } => {
                let _ = qtile_tx.send(QtileCommand::FocusClicked {
                    wid: wid.clone(),
                    fallback_wids: fallback_wids.clone(),
                });
            }
            SwitcherAction::CloseWindow { wid } => {
                let _ = qtile_tx.send(QtileCommand::CloseWindow { wid: wid.clone() });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    type RecordedCall = (Option<Vec<String>>, Option<String>, Option<Vec<String>>);

    #[derive(Default)]
    struct MockQtile {
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl QtileClientTrait for MockQtile {
        fn call(
            &self,
            object: Option<Vec<String>>,
            function: Option<String>,
            args: Option<Vec<String>>,
        ) -> anyhow::Result<serde_json::Value> {
            self.calls.lock().unwrap().push((object, function, args));
            Ok(serde_json::Value::Null)
        }
    }

    #[test]
    fn commit_selection_fires_alt_release_and_verifies_surviving_wid() {
        let mock = MockQtile::default();
        execute_qtile_action(
            &mock,
            &SwitcherAction::CommitSelection {
                candidate_wids: vec!["30".into(), "40".into(), "10".into()],
                override_focus: true,
            },
        );
        let calls = mock.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1.as_deref(), Some("fire_user_hook"));
        assert_eq!(calls[1].1.as_deref(), Some("eval"));
        let expr = &calls[1].2.as_ref().unwrap()[0];
        assert!(expr.contains("[30, 40, 10]"), "got: {expr}");
        assert!(expr.contains("windows_map.get(_wid)"), "got: {expr}");
    }

    #[test]
    fn safe_focus_eval_filters_non_numeric_wids() {
        let expr = build_safe_focus_eval(&["not-a-num".into(), "42".into()], false).unwrap();
        assert!(expr.contains("[42]"));
        assert!(!expr.contains("not-a-num"));
        assert!(build_safe_focus_eval(&["bad".into()], false).is_none());
    }
}
