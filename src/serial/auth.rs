//! Serial console login (getty → login → shell).

use anyhow::{bail, Result};
use std::time::{Duration, Instant};

use super::ansi::strip_ansi_codes;
use super::console::Console;
use super::protocol::{login_ok_marker, login_probe};

/// Logins rejected before giving up.
const MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    LoginPrompt,
    PasswordPrompt,
    Shell,
}

impl Console {
    /// Log in on the serial getty and wait until the shell runs commands.
    ///
    /// Once the password is sent, a probe that prints a marker is typed
    /// whenever the console has been quiet for a second; the marker only
    /// appears when a shell ran it.
    pub fn login(&mut self, username: &str, password: &str, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut state = State::LoginPrompt;
        let mut rejected = 0u32;
        let mut quiet_since = Instant::now();

        self.send("\n")?;
        while Instant::now() < deadline {
            if state == State::Shell && quiet_since.elapsed() >= Duration::from_secs(1) {
                self.send(&login_probe())?;
                quiet_since = Instant::now();
            }
            let Some(line) = self.recv_line(Duration::from_millis(200))? else {
                continue;
            };
            quiet_since = Instant::now();
            let lower = strip_ansi_codes(&line).to_lowercase();

            if state != State::LoginPrompt
                && (lower.contains("login incorrect") || lower.contains("authentication failure"))
            {
                rejected += 1;
                if rejected >= MAX_ATTEMPTS {
                    bail!(
                        "login as {username} was rejected {rejected} times\n\nLast output:\n{}",
                        self.tail()
                    );
                }
                state = State::LoginPrompt;
                continue;
            }
            match state {
                State::LoginPrompt if lower.contains("login:") => {
                    self.send(&format!("{username}\n"))?;
                    state = State::PasswordPrompt;
                }
                State::PasswordPrompt if lower.contains("password") => {
                    self.send(&format!("{password}\n"))?;
                    state = State::Shell;
                }
                State::Shell if strip_ansi_codes(&line).contains(&login_ok_marker()) => return Ok(()),
                _ => {}
            }
        }
        bail!(
            "login as {username} timed out after {timeout:?} ({state:?})\n\nLast output:\n{}",
            self.tail()
        )
    }
}

impl Console {
    /// Wait until a shell that logged itself in (an autologin console) runs
    /// commands: type a probe whenever the console has been quiet for a
    /// second, until its marker appears. Echo may be on; the echoed probe
    /// never contains the marker.
    pub fn wait_shell(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut quiet_since = Instant::now();
        self.send(&login_probe())?;
        while Instant::now() < deadline {
            if quiet_since.elapsed() >= Duration::from_secs(1) {
                self.send(&login_probe())?;
                quiet_since = Instant::now();
            }
            let Some(line) = self.recv_line(Duration::from_millis(200))? else {
                continue;
            };
            quiet_since = Instant::now();
            if strip_ansi_codes(&line).contains(&login_ok_marker()) {
                return Ok(());
            }
        }
        bail!(
            "no shell took commands on the serial console within {timeout:?}\n\nLast output:\n{}",
            self.tail()
        )
    }
}
