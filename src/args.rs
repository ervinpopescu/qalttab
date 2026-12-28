use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

/// Window manager backend selection.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Use qtile-rs on macOS and Python Qtile (alttab_hooks) on Linux unless
    /// `--qtile-socket` or `QALTTAB_BACKEND=qtile-rs` is set.
    #[default]
    Auto,
    /// Legacy Python Qtile backend using `qtile-cmd-client` and `alttab_hooks`.
    Python,
    /// Pure-Rust `qtile-rs` backend using JSON IPC and `subscribe` event stream.
    #[value(name = "qtile-rs")]
    QtileRs,
}

/// Optional one-shot trigger command sent to a running `qalttab` daemon.
#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerCommand {
    /// Advance selection to the next MRU window (opens the overlay if hidden).
    Cycle,
    /// Move selection to the previous MRU window (opens the overlay if hidden).
    CyclePrev,
    /// Commit the current selection and hide the overlay.
    Commit,
    /// Hide the overlay without changing focus.
    Cancel,
}

impl TriggerCommand {
    pub fn wire_message_type(self) -> &'static str {
        match self {
            Self::Cycle => "cycle_next",
            Self::CyclePrev => "cycle_prev",
            Self::Commit => "commit",
            Self::Cancel => "cancel",
        }
    }
}

/// Qtile alttab window
#[derive(Parser, Debug, Clone, Default)]
#[command(version, about, long_about = None)]
pub struct Args {
    /// Window manager backend (`auto`, `python`, or `qtile-rs`).
    #[arg(long, value_enum, env = "QALTTAB_BACKEND", default_value_t = BackendMode::Auto)]
    pub backend: BackendMode,

    /// Override the path to the qalttab local control Unix socket.
    #[arg(long, env = "QALTTAB_SOCKET")]
    pub socket: Option<PathBuf>,

    /// Override the path to the qtile-rs JSON IPC Unix socket.
    #[arg(long, env = "QTILE_SOCKET")]
    pub qtile_socket: Option<PathBuf>,

    /// Send a trigger command to a running qalttab instance and exit.
    #[command(subcommand)]
    pub command: Option<TriggerCommand>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_with_no_args() {
        let args = Args::try_parse_from(["qalttab"]).unwrap();
        assert_eq!(args.backend, BackendMode::Auto);
        assert!(args.command.is_none());
    }

    #[test]
    fn parses_qtile_rs_backend_and_socket_flags() {
        let args = Args::try_parse_from([
            "qalttab",
            "--backend",
            "qtile-rs",
            "--socket",
            "/tmp/qalttab.sock",
            "--qtile-socket",
            "/tmp/qtilesocket.0",
        ])
        .unwrap();
        assert_eq!(args.backend, BackendMode::QtileRs);
        assert_eq!(args.socket, Some(PathBuf::from("/tmp/qalttab.sock")));
        assert_eq!(args.qtile_socket, Some(PathBuf::from("/tmp/qtilesocket.0")));
    }

    #[test]
    fn parses_trigger_subcommands() {
        for (sub, expected) in [
            ("cycle", TriggerCommand::Cycle),
            ("cycle-prev", TriggerCommand::CyclePrev),
            ("commit", TriggerCommand::Commit),
            ("cancel", TriggerCommand::Cancel),
        ] {
            let args = Args::try_parse_from(["qalttab", sub]).unwrap();
            assert_eq!(args.command, Some(expected));
        }
    }

    #[test]
    fn rejects_unknown_flag() {
        assert!(Args::try_parse_from(["qalttab", "--nonexistent"]).is_err());
    }

    #[test]
    fn rejects_unknown_positional() {
        assert!(Args::try_parse_from(["qalttab", "extra"]).is_err());
    }

    #[test]
    fn help_flag_exits_with_display_help() {
        let err = Args::try_parse_from(["qalttab", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
    }

    #[test]
    fn version_flag_exits_with_display_version() {
        let err = Args::try_parse_from(["qalttab", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
    }
}
