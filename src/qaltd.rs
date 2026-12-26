use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::process::{Child, ChildStdout, Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltKeyEvent {
    Pressed,
    Released,
}

pub fn is_alt_release_event(line: &str) -> bool {
    parse_alt_event(line) == Some(AltKeyEvent::Released)
}

pub fn parse_alt_event(line: &str) -> Option<AltKeyEvent> {
    if !(line.contains("KEY_LEFTALT") || line.contains("KEY_RIGHTALT")) {
        return None;
    }
    if line.contains("released") {
        Some(AltKeyEvent::Released)
    } else if line.contains("pressed") {
        Some(AltKeyEvent::Pressed)
    } else {
        None
    }
}

/// Non-blocking reader over `libinput debug-events --show-keycodes` stdout.
pub struct AltMonitor {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    buf: Vec<u8>,
}

impl AltMonitor {
    pub fn spawn() -> Self {
        match Command::new("libinput")
            .args(["debug-events", "--show-keycodes"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let stdout = child.stdout.take();
                if let Some(ref out) = stdout {
                    set_fd_nonblocking(out.as_raw_fd());
                }
                Self {
                    child: Some(child),
                    stdout,
                    buf: Vec::with_capacity(512),
                }
            }
            Err(e) => {
                log::warn!("Failed to start libinput ({e}); Alt release detection disabled");
                Self {
                    child: None,
                    stdout: None,
                    buf: Vec::new(),
                }
            }
        }
    }

    pub fn raw_fd(&self) -> Option<RawFd> {
        self.stdout.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drain available bytes without blocking and return all parsed Alt key events.
    pub fn poll_events(&mut self) -> Vec<AltKeyEvent> {
        let mut events = Vec::new();
        let Some(ref mut stdout) = self.stdout else {
            return events;
        };

        let mut chunk = [0u8; 4096];
        let mut eof = false;
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    log::warn!("libinput read error: {e}");
                    eof = true;
                    break;
                }
            }
        }

        let mut consumed = 0;
        while let Some(rel_nl) = self.buf[consumed..].iter().position(|&b| b == b'\n') {
            let end = consumed + rel_nl;
            if let Ok(line) = std::str::from_utf8(&self.buf[consumed..end])
                && let Some(ev) = parse_alt_event(line)
            {
                events.push(ev);
            }
            consumed = end + 1;
        }
        if consumed > 0 {
            self.buf.drain(..consumed);
        }

        if eof {
            log::warn!("libinput stream closed");
            self.stdout = None;
        }

        events
    }
}

impl Drop for AltMonitor {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn set_fd_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_alt_released_is_detected() {
        assert!(is_alt_release_event(
            "event5  KEYBOARD_KEY  +0.001s  KEY_LEFTALT (56) released"
        ));
    }

    #[test]
    fn right_alt_released_is_detected() {
        assert!(is_alt_release_event(
            "event5  KEYBOARD_KEY  +0.001s  KEY_RIGHTALT (100) released"
        ));
    }

    #[test]
    fn left_alt_pressed_is_detected_as_pressed_not_released() {
        let line = "event5  KEYBOARD_KEY  +0.001s  KEY_LEFTALT (56) pressed";
        assert!(!is_alt_release_event(line));
        assert_eq!(parse_alt_event(line), Some(AltKeyEvent::Pressed));
    }

    #[test]
    fn unrelated_key_released_is_not_an_alt_release() {
        assert!(!is_alt_release_event(
            "event5  KEYBOARD_KEY  +0.001s  KEY_SPACE (57) released"
        ));
    }

    #[test]
    fn empty_line_is_not_an_alt_release() {
        assert!(!is_alt_release_event(""));
    }
}
