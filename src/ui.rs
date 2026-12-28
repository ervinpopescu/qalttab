use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use anyhow::{Context, bail};
#[cfg(target_os = "linux")]
use qtile_client_lib::utils::client::{CallResult, InteractiveCommandClient};

use crate::args::{Args, BackendMode};
use crate::config::Config;
use crate::ipc::{IpcServer, get_socket_path, send_trigger};
use crate::qtile_rs::{QtileRsClient, SharedMruState, resolve_qtile_socket_path};
use crate::state::SwitcherAction;

pub use crate::render::truncate_window_name;
pub use crate::state::{AppEvent, MessageType, Response, WindowEntry};

/// Abstraction over the legacy Python Qtile IPC client.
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

/// Production Python Qtile implementation using `InteractiveCommandClient` from qtile-cmd-client.
#[cfg(target_os = "linux")]
pub struct IccQtileClient;

#[cfg(target_os = "linux")]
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

/// Window manager side-effect abstraction shared across Python Qtile and `qtile-rs`.
pub trait WmBackend: Send + Sync {
    fn commit_selection(&self, candidate_wids: &[String], override_focus: bool);
    fn focus_clicked(&self, wid: &str, fallback_wids: &[String]);
    fn close_window(&self, wid: &str);
    fn query_live_wids(&self) -> Option<HashSet<String>>;
}

/// Python Qtile backend using `fire_user_hook`, `eval`, and `qtile-cmd-client`.
pub struct PythonQtileBackend {
    client: Arc<dyn QtileClientTrait>,
}

impl PythonQtileBackend {
    pub fn new(client: Arc<dyn QtileClientTrait>) -> Self {
        Self { client }
    }
}

impl WmBackend for PythonQtileBackend {
    fn commit_selection(&self, candidate_wids: &[String], override_focus: bool) {
        execute_qtile_action(
            self.client.as_ref(),
            &SwitcherAction::CommitSelection {
                candidate_wids: candidate_wids.to_vec(),
                override_focus,
            },
        );
    }

    fn focus_clicked(&self, wid: &str, fallback_wids: &[String]) {
        execute_qtile_action(
            self.client.as_ref(),
            &SwitcherAction::FocusClicked {
                wid: wid.to_owned(),
                fallback_wids: fallback_wids.to_vec(),
            },
        );
    }

    fn close_window(&self, wid: &str) {
        execute_qtile_action(
            self.client.as_ref(),
            &SwitcherAction::CloseWindow {
                wid: wid.to_owned(),
            },
        );
    }

    fn query_live_wids(&self) -> Option<HashSet<String>> {
        query_live_wids(self.client.as_ref())
    }
}

/// Pure-Rust `qtile-rs` backend speaking direct JSON IPC (no `eval`, `marshal`, or `fire_user_hook`).
pub struct QtileRsBackend {
    client: QtileRsClient,
    mru: Arc<SharedMruState>,
}

impl QtileRsBackend {
    pub fn new(client: QtileRsClient, mru: Arc<SharedMruState>) -> Self {
        Self { client, mru }
    }
}

impl WmBackend for QtileRsBackend {
    fn commit_selection(&self, candidate_wids: &[String], _override_focus: bool) {
        if candidate_wids.is_empty() {
            return;
        }
        let groups = self.mru.window_groups();
        if let Err(e) = self.client.focus_candidates(candidate_wids, &groups) {
            log::warn!("qtile-rs focus selection failed: {e}");
        }
    }

    fn focus_clicked(&self, wid: &str, fallback_wids: &[String]) {
        let mut all = Vec::with_capacity(1 + fallback_wids.len());
        all.push(wid.to_owned());
        all.extend(fallback_wids.iter().cloned());
        let groups = self.mru.window_groups();
        if let Err(e) = self.client.focus_candidates(&all, &groups) {
            log::warn!("qtile-rs focus clicked window {wid} failed: {e}");
        }
    }

    fn close_window(&self, wid: &str) {
        if let Err(e) = self.client.kill_window(wid) {
            log::warn!("qtile-rs kill window {wid} failed: {e}");
        }
    }

    fn query_live_wids(&self) -> Option<HashSet<String>> {
        match self.client.fetch_snapshot() {
            Ok(snap) => Some(snap.windows.into_iter().map(|w| w.id).collect()),
            Err(e) => {
                log::warn!("qtile-rs live WID query failed: {e}");
                None
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum QtileCommand {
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
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    QueryLiveWids,
}

/// Parse the JSON array of live window IDs returned by Qtile's `eval` command.
pub fn parse_live_wids_response(val: serde_json::Value) -> Option<HashSet<String>> {
    let val = match val {
        serde_json::Value::Array(mut a) if a.len() == 2 => a.remove(1),
        other => other,
    };
    let json_str = val.as_str()?;
    let wids: Vec<String> = serde_json::from_str(json_str).ok()?;
    Some(wids.into_iter().collect())
}

pub fn query_live_wids(qtile: &dyn QtileClientTrait) -> Option<HashSet<String>> {
    let expr = r#"__import__("json").dumps([str(w) for w in self.windows_map.keys()])"#.to_owned();
    match qtile.call(Some(vec![]), Some("eval".into()), Some(vec![expr])) {
        Ok(val) => parse_live_wids_response(val),
        Err(e) => {
            log::warn!("Qtile live WID query failed: {e}");
            None
        }
    }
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

/// Execute a single `SwitcherAction` Python Qtile side effect cleanly (also testable with mock).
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

#[cfg(target_os = "linux")]
pub(crate) fn create_wake_pipe() -> anyhow::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("pipe2 failed");
    }
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn create_wake_pipe() -> anyhow::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("pipe failed");
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0
        {
            return Err(std::io::Error::last_os_error()).context("fcntl(FD_CLOEXEC) failed");
        }
        let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if fl_flags < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) } < 0
        {
            return Err(std::io::Error::last_os_error()).context("fcntl(O_NONBLOCK) failed");
        }
    }
    Ok((read_fd, write_fd))
}

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_PIPE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_shutdown_signal(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    let fd = SHUTDOWN_PIPE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 1u8;
        let _ = unsafe { libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

/// Returns `true` once `SIGTERM` or `SIGINT` has been received.
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

/// RAII guard for clean `SIGTERM`/`SIGINT` handling via a nonblocking self-pipe.
pub struct ShutdownSignals {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
    prev_term: libc::sigaction,
    prev_int: libc::sigaction,
}

impl ShutdownSignals {
    pub fn raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }
}

impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        unsafe {
            libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
        }
        SHUTDOWN_PIPE_FD.store(-1, Ordering::Release);
    }
}

/// Install `SIGTERM` and `SIGINT` handlers that set `shutdown_requested()` and
/// wake any blocking `poll()` immediately so `Drop` handlers clean up child
/// processes and the IPC socket.
pub fn install_shutdown_signals() -> anyhow::Result<ShutdownSignals> {
    let (read_fd, write_fd) = create_wake_pipe()?;
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
    SHUTDOWN_PIPE_FD.store(write_fd.as_raw_fd(), Ordering::Release);

    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handle_shutdown_signal as *const () as usize;
    action.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
    }

    let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
    let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };

    if unsafe { libc::sigaction(libc::SIGTERM, &action, &mut prev_term) } != 0 {
        SHUTDOWN_PIPE_FD.store(-1, Ordering::Release);
        return Err(std::io::Error::last_os_error()).context("sigaction(SIGTERM) failed");
    }
    if unsafe { libc::sigaction(libc::SIGINT, &action, &mut prev_int) } != 0 {
        unsafe {
            libc::sigaction(libc::SIGTERM, &prev_term, std::ptr::null_mut());
        }
        SHUTDOWN_PIPE_FD.store(-1, Ordering::Release);
        return Err(std::io::Error::last_os_error()).context("sigaction(SIGINT) failed");
    }

    Ok(ShutdownSignals {
        read_fd,
        _write_fd: write_fd,
        prev_term,
        prev_int,
    })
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

/// Resolve whether this run uses `qtile-rs` or legacy Python Qtile.
pub fn resolve_use_qtile_rs(args: &Args) -> anyhow::Result<bool> {
    match args.backend {
        BackendMode::QtileRs => Ok(true),
        BackendMode::Python => {
            if cfg!(target_os = "macos") {
                bail!("Python Qtile backend is only supported on Linux; use `--backend qtile-rs`");
            }
            Ok(false)
        }
        BackendMode::Auto => {
            if cfg!(target_os = "macos") {
                Ok(true)
            } else {
                Ok(args
                    .qtile_socket
                    .as_ref()
                    .is_some_and(|p| !p.as_os_str().is_empty()))
            }
        }
    }
}

pub fn run_ui() -> anyhow::Result<()> {
    run_ui_with_args(&Args::default())
}

pub fn run_ui_with_args(args: &Args) -> anyhow::Result<()> {
    let socket_path = get_socket_path(args.socket.as_deref());
    if let Some(trigger) = args.command {
        return send_trigger(&socket_path, trigger.wire_message_type());
    }

    let use_qtile_rs = resolve_use_qtile_rs(args)?;
    let _instance_lock = acquire_instance_lock(&socket_path)?;
    let config = load_config();
    let ipc = IpcServer::bind(Some(&socket_path))?;

    #[cfg(target_os = "macos")]
    {
        let _ = use_qtile_rs;
        let qtile_sock = resolve_qtile_socket_path(args.qtile_socket.as_deref());
        let client = QtileRsClient::new(qtile_sock);
        let mru = Arc::new(SharedMruState::new());
        let backend: Arc<dyn WmBackend> =
            Arc::new(QtileRsBackend::new(client.clone(), Arc::clone(&mru)));
        crate::macos::run_macos_ui(config, ipc, client, mru, backend)
    }

    #[cfg(target_os = "linux")]
    {
        linux::run_linux_ui(args, use_qtile_rs, config, ipc)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashSet;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::time::Instant;

    use anyhow::{Context, bail};

    use super::{
        IccQtileClient, PythonQtileBackend, QtileCommand, QtileRsBackend, WmBackend,
        create_wake_pipe, install_shutdown_signals, resolve_qtile_socket_path, shutdown_requested,
    };
    use crate::args::Args;
    use crate::config::Config;
    use crate::ipc::IpcServer;
    use crate::qaltd::{AltKeyEvent, AltMonitor};
    use crate::qtile_rs::{QtileRsClient, QtileRsSubscriber, SharedMruState};
    use crate::render::{CardRect, Renderer};
    use crate::state::{MessageType, PointerEvent, SwitcherAction, SwitcherState};
    use crate::wayland::{KeyEvent, WaylandOverlay};

    enum WorkerWake {
        LiveWids(HashSet<String>),
        MruWake,
    }

    fn write_wake_byte(fd: libc::c_int) {
        let byte = [1u8; 1];
        let _ = unsafe { libc::write(fd, byte.as_ptr().cast(), 1) };
    }

    fn spawn_qtile_worker(
        backend: Arc<dyn WmBackend>,
        wake_tx: Sender<WorkerWake>,
        wake_fd: Arc<OwnedFd>,
    ) -> Sender<QtileCommand> {
        let (tx, rx) = mpsc::channel::<QtileCommand>();
        std::thread::Builder::new()
            .name("qtile-ipc".into())
            .spawn(move || {
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        QtileCommand::QueryLiveWids => {
                            if let Some(live_wids) = backend.query_live_wids()
                                && wake_tx.send(WorkerWake::LiveWids(live_wids)).is_ok()
                            {
                                write_wake_byte(wake_fd.as_raw_fd());
                            }
                        }
                        QtileCommand::CommitSelection {
                            candidate_wids,
                            override_focus,
                        } => backend.commit_selection(&candidate_wids, override_focus),
                        QtileCommand::FocusClicked { wid, fallback_wids } => {
                            backend.focus_clicked(&wid, &fallback_wids)
                        }
                        QtileCommand::CloseWindow { wid } => backend.close_window(&wid),
                    }
                }
            })
            .expect("failed to spawn qtile-ipc worker thread");
        tx
    }

    pub fn run_linux_ui(
        args: &Args,
        use_qtile_rs: bool,
        config: Config,
        mut ipc: IpcServer,
    ) -> anyhow::Result<()> {
        let shutdown = install_shutdown_signals()?;
        let mut wayland = WaylandOverlay::connect()?;
        let mut alt_monitor = AltMonitor::spawn();
        let (wake_read, wake_write) = create_wake_pipe()?;
        let wake_write = Arc::new(wake_write);
        let (wake_tx, wake_rx): (Sender<WorkerWake>, Receiver<WorkerWake>) = mpsc::channel();

        let mut mru_state: Option<Arc<SharedMruState>> = None;
        let wake_pending = Arc::new(AtomicBool::new(false));
        let mut _subscriber: Option<QtileRsSubscriber> = None;

        let backend: Arc<dyn WmBackend> = if use_qtile_rs {
            let qtile_sock = resolve_qtile_socket_path(args.qtile_socket.as_deref());
            let client = QtileRsClient::new(qtile_sock);
            let mru = Arc::new(SharedMruState::new());
            let sub_tx = wake_tx.clone();
            let sub_wake = Arc::clone(&wake_write);
            _subscriber = Some(QtileRsSubscriber::spawn_coalesced(
                client.clone(),
                Arc::clone(&mru),
                Arc::clone(&wake_pending),
                move || {
                    if sub_tx.send(WorkerWake::MruWake).is_ok() {
                        write_wake_byte(sub_wake.as_raw_fd());
                    }
                },
            ));
            mru_state = Some(Arc::clone(&mru));
            Arc::new(QtileRsBackend::new(client, mru))
        } else {
            Arc::new(PythonQtileBackend::new(Arc::new(IccQtileClient)))
        };

        let qtile_tx = spawn_qtile_worker(backend, wake_tx, wake_write);

        let mut state = SwitcherState::new();
        let mut renderer = Renderer::new(config);
        renderer.set_output_bounds(wayland.state.output_size);
        let mut cards: Vec<CardRect> = Vec::new();
        let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(8);

        loop {
            if shutdown_requested() {
                break;
            }

            // Prepare Wayland read guard before blocking in poll().
            let read_guard = match wayland.prepare_read()? {
                Some(g) => Some(g),
                None => {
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

            let wake_idx = pollfds.len();
            pollfds.push(libc::pollfd {
                fd: wake_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });

            pollfds.push(libc::pollfd {
                fd: shutdown.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });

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
                if shutdown_requested() {
                    break;
                }
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).context("poll() failed");
            }
            if shutdown_requested() {
                drop(read_guard);
                break;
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
                    let actions =
                        dispatch_ipc_response(&mut state, seq, response, mru_state.as_deref(), now);
                    apply_actions(
                        &actions,
                        &state,
                        &mut renderer,
                        &mut wayland,
                        &mut cards,
                        &qtile_tx,
                    )?;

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
                if ipc.has_pending_conns() {
                    let now = Instant::now();
                    for (seq, response) in ipc.poll_messages() {
                        let actions = dispatch_ipc_response(
                            &mut state,
                            seq,
                            response,
                            mru_state.as_deref(),
                            now,
                        );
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

            // 4. Process Wayland keyboard / pointer / surface-closed / toplevel-closed events.
            process_wayland_events(
                &mut wayland,
                &mut state,
                &mut renderer,
                &mut cards,
                &qtile_tx,
            )?;

            // 5. Reconcile open switcher list when Qtile live-WID or qtile-rs MRU updates arrive.
            if (pollfds[wake_idx].revents & libc::POLLIN) != 0 {
                let mut drain = [0u8; 64];
                loop {
                    let n = unsafe {
                        libc::read(
                            wake_read.as_raw_fd(),
                            drain.as_mut_ptr().cast(),
                            drain.len(),
                        )
                    };
                    if n <= 0 {
                        break;
                    }
                }
                while let Ok(msg) = wake_rx.try_recv() {
                    match msg {
                        WorkerWake::LiveWids(live_wids) => {
                            let actions = state.on_live_wids(&live_wids, Instant::now());
                            apply_actions(
                                &actions,
                                &state,
                                &mut renderer,
                                &mut wayland,
                                &mut cards,
                                &qtile_tx,
                            )?;
                        }
                        WorkerWake::MruWake => {
                            // Clear before reading snapshot so concurrent updates re-arm wakeup.
                            wake_pending.store(false, Ordering::Release);
                            if let Some(ref mru) = mru_state {
                                let (rev, wins) = mru.snapshot();
                                let actions = state.on_mru_update_rev(rev, &wins);
                                apply_actions(
                                    &actions,
                                    &state,
                                    &mut renderer,
                                    &mut wayland,
                                    &mut cards,
                                    &qtile_tx,
                                )?;
                                if !state.is_visible {
                                    renderer
                                        .icons
                                        .prewarm(wins.iter().take(16).map(|w| w.class.as_str()), 2);
                                }
                            }
                        }
                    }
                }
            }
        }

        let _ = wayland.hide();
        drop(_subscriber);
        drop(qtile_tx);
        drop(alt_monitor);
        drop(ipc);
        Ok(())
    }

    fn dispatch_ipc_response(
        state: &mut SwitcherState,
        seq: u64,
        response: crate::state::Response,
        mru: Option<&SharedMruState>,
        now: Instant,
    ) -> Vec<SwitcherAction> {
        if matches!(
            response.message_type,
            MessageType::CycleNext | MessageType::CyclePrev
        ) {
            if let Some(mru_state) = mru {
                let (rev, snap) = mru_state.snapshot();
                return state.on_ipc_message_with_mru_rev(seq, response, Some((rev, &snap)), now);
            }
            return state.on_ipc_message_with_mru_rev(seq, response, None, now);
        }
        state.on_ipc_message_with_mru_rev(seq, response, None, now)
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
            let _ = state.on_escape();
            cards.clear();
            renderer.release_surface_memory();
        }

        if !wayland.state.key_events.is_empty() {
            let key_events = std::mem::take(&mut wayland.state.key_events);
            let now = Instant::now();
            for kev in key_events {
                let actions = match kev {
                    KeyEvent::Escape => state.on_escape(),
                    KeyEvent::TabNext => state.on_step(1),
                    KeyEvent::TabPrev => state.on_step(-1),
                    KeyEvent::AltReleased => state.on_alt_released(now),
                };
                apply_actions(&actions, state, renderer, wayland, cards, qtile_tx)?;
                if !state.is_visible {
                    wayland.state.pointer_events.clear();
                    return Ok(());
                }
            }
        }

        if wayland.state.toplevel_closed {
            wayland.state.toplevel_closed = false;
            if state.is_visible {
                let _ = qtile_tx.send(QtileCommand::QueryLiveWids);
            }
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
                        let actions = state.on_middle_click_card(win_idx, Instant::now());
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
    fn parse_live_wids_handles_tuple_and_string_responses() {
        let tuple = serde_json::json!([true, r#"["10", "20", "30"]"#]);
        let set = parse_live_wids_response(tuple).unwrap();
        assert_eq!(set.len(), 3);
        assert!(set.contains("20"));

        let plain = serde_json::json!(r#"["42"]"#);
        let set2 = parse_live_wids_response(plain).unwrap();
        assert!(set2.contains("42"));
    }

    #[test]
    fn safe_focus_eval_filters_non_numeric_wids() {
        let expr = build_safe_focus_eval(&["not-a-num".into(), "42".into()], false).unwrap();
        assert!(expr.contains("[42]"));
        assert!(!expr.contains("not-a-num"));
        assert!(build_safe_focus_eval(&["bad".into()], false).is_none());
    }

    #[test]
    fn resolve_backend_respects_platform_and_explicit_flags() {
        let auto = Args::default();
        assert_eq!(
            resolve_use_qtile_rs(&auto).unwrap(),
            cfg!(target_os = "macos")
        );

        let explicit_rs = Args {
            backend: BackendMode::QtileRs,
            ..Args::default()
        };
        assert!(resolve_use_qtile_rs(&explicit_rs).unwrap());

        let with_sock = Args {
            qtile_socket: Some("/tmp/qtilesocket.0".into()),
            ..Args::default()
        };
        assert!(resolve_use_qtile_rs(&with_sock).unwrap());
    }
}
