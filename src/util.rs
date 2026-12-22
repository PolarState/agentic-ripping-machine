//! Small shared helpers.

use std::fmt;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// UTC time, ISO 8601 to the second, e.g. 2026-12-18T02:15:42+00:00.
pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// A request a tool will not carry out, with the reason. The agent sees the reason; it is not a failure.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Shorthand: `return refuse(format!(...))`.
pub fn refuse<T>(msg: impl Into<String>) -> anyhow::Result<T> {
    Err(Refused(msg.into()).into())
}

/// Run a command to completion with a time limit, capturing stdout and stderr (lossy UTF-8 is the
/// caller's choice via `text`). Kills it at the limit and returns an error naming the command.
pub fn run(cmd: &mut Command, timeout: Option<Duration>) -> anyhow::Result<Output> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("{:?}: {e}", cmd.get_program()))?;
    let Some(limit) = timeout else {
        return Ok(child.wait_with_output()?);
    };
    // Read the pipes on threads so a chatty child cannot block on a full pipe while we wait.
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || {
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut out, &mut b).ok();
        b
    });
    let te = std::thread::spawn(move || {
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut err, &mut b).ok();
        b
    });
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > limit {
            child.kill().ok();
            child.wait().ok();
            anyhow::bail!(Timeout(format!("{:?} still running after {} s", cmd.get_program(), limit.as_secs())));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    Ok(Output { status, stdout: to.join().unwrap_or_default(), stderr: te.join().unwrap_or_default() })
}

/// A command killed at its time limit (from `run`).
#[derive(Debug)]
pub struct Timeout(pub String);

impl fmt::Display for Timeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Timeout {}

pub fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The last `n` characters of `s` (for error messages).
pub fn tail(s: &str, n: usize) -> &str {
    let start = s.char_indices().rev().nth(n.saturating_sub(1)).map(|(i, _)| i).unwrap_or(0);
    &s[start..]
}

pub const MAKEMKVCON_DEFAULT: &str = "makemkvcon";

/// makemkvcon, or $MAKEMKVCON.
pub fn makemkvcon() -> String {
    let m = &crate::config::get().paths.makemkvcon;
    if m.is_empty() { MAKEMKVCON_DEFAULT.into() } else { m.clone() }
}

/// An exclusive flock on a file, released when dropped. Dropping unlocks it rather than only closing the file: the
/// lock belongs to the open file, and a child another thread is starting holds a copy of it until it execs.
pub struct FileLock(std::fs::File);

impl FileLock {
    /// Lock `p` (created if missing) without waiting; None when it is locked already.
    pub fn take(p: &std::path::Path) -> std::io::Result<Option<FileLock>> {
        use std::os::fd::AsRawFd;
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p)?;
        // SAFETY: flock on an owned, open descriptor.
        let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        Ok((r == 0).then(|| FileLock(f)))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on an owned, open descriptor.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Dropping releases the lock even while a copy of the descriptor (a fork's, here a dup) is still open.
    #[test]
    fn file_lock_is_released_with_a_copy_open() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("lock");
        let l = FileLock::take(&p).unwrap().unwrap();
        assert!(FileLock::take(&p).unwrap().is_none());
        let _copy = l.0.try_clone().unwrap();
        drop(l);
        assert!(FileLock::take(&p).unwrap().is_some());
    }
}
