#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use qalttab::ipc::IpcServer;
use qalttab::qaltd::AltMonitor;
use qalttab::ui::{install_shutdown_signals, shutdown_requested};

fn temp_sock(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "qalttab_shutdown_{}_{name}.sock",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

#[test]
fn sigterm_wakes_poll_loop_and_cleans_up_child_and_ipc_socket() {
    let sock_path = temp_sock("sigterm");
    let shutdown = install_shutdown_signals().expect("install signal handlers");
    let ipc = IpcServer::bind(Some(&sock_path)).expect("bind ipc socket");
    let mut cmd = Command::new("sleep");
    cmd.arg("60");
    let monitor = AltMonitor::spawn_command(cmd).expect("spawn child");
    let child_pid = monitor.child_id().expect("child pid") as libc::pid_t;

    assert!(sock_path.exists(), "socket must exist before SIGTERM");
    assert_eq!(
        unsafe { libc::kill(child_pid, 0) },
        0,
        "child must be alive before SIGTERM"
    );

    let pid = unsafe { libc::getpid() };
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    });

    let mut pollfds = [
        libc::pollfd {
            fd: ipc.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: shutdown.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    let deadline = Instant::now() + Duration::from_secs(2);
    while !shutdown_requested() && Instant::now() < deadline {
        let _ = unsafe { libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 500) };
    }
    sender.join().unwrap();

    assert!(
        shutdown_requested(),
        "SIGTERM must set shutdown_requested()"
    );

    drop(monitor);
    drop(ipc);
    drop(shutdown);

    assert!(
        !sock_path.exists(),
        "IPC socket must be removed on SIGTERM shutdown"
    );
    assert_ne!(
        unsafe { libc::kill(child_pid, 0) },
        0,
        "child process must be terminated and reaped on SIGTERM shutdown"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn pdeathsig_terminates_child_when_spawning_thread_exits() {
    // Leak AltMonitor intentionally so Drop does not run, proving PR_SET_PDEATHSIG
    // alone kills the child when the spawning thread exits.
    let child_pid = std::thread::spawn(|| {
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let monitor = AltMonitor::spawn_command(cmd).expect("spawn child");
        let pid = monitor.child_id().expect("child pid") as libc::pid_t;
        std::mem::forget(monitor);
        pid
    })
    .join()
    .expect("spawner thread panicked");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut status: libc::c_int = 0;
    let mut reaped = false;
    while Instant::now() < deadline {
        let rc = unsafe { libc::waitpid(child_pid, &mut status, libc::WNOHANG) };
        if rc == child_pid {
            reaped = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    if !reaped {
        unsafe {
            libc::kill(child_pid, libc::SIGKILL);
            libc::waitpid(child_pid, &mut status, 0);
        }
        panic!("child {child_pid} survived parent thread exit (PR_SET_PDEATHSIG did not fire)");
    }

    assert!(
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGTERM,
        "expected child killed by SIGTERM via PR_SET_PDEATHSIG, got status={status}"
    );
}
