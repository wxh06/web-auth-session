//! The channel from the browser's handler launch to the waiting session: a
//! named pipe, and next to it a one-line `/bin/sh` script that writes its
//! argument into the pipe, both in a directory private to the session.
//!
//! The registered handler runs `/bin/sh <dir>/deliver %u`. That keeps the
//! caller's executable, and its path, out of the desktop entry, so nothing
//! has to intercept a second launch of the program. A delivery made after
//! this process died without cleaning up blocks in the script's `open` until
//! the system kills it; nothing else is affected.

use std::fs::{self, DirBuilder, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{CWD, Mode, OFlags, mkfifoat, open};
use rustix::io::Errno;
use url::Url;

use super::platform;
use crate::Error;

/// The script writes to this name.
const PIPE: &str = "callback";
const SCRIPT: &str = "deliver";
const SCRIPT_BODY: &str = include_str!("deliver.sh");

pub(super) struct CallbackPipe {
    pipe: File,
    dir: PathBuf,
}

impl CallbackPipe {
    /// Create `dir`, readable only by this user. One that a killed session
    /// left behind is replaced: the caller holds the lock that keeps any
    /// other session out of it.
    pub(super) fn create(dir: &Path) -> io::Result<Self> {
        match fs::remove_dir_all(dir) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::create_dir_all(dir.parent().expect("the pipe directory has a parent"))?;
        DirBuilder::new().mode(0o700).create(dir)?;
        let dir = dir.to_owned();
        let pipe_path = dir.join(PIPE);
        mkfifoat(CWD, &pipe_path, Mode::RUSR | Mode::WUSR)?;
        // Opened for writing too, so this process always counts as a writer:
        // the pipe then never reports end-of-file or POLLHUP after a
        // delivery closes it. Opening a FIFO read-write is Linux behaviour
        // (fifo(7)).
        let pipe = File::from(open(
            &pipe_path,
            OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        fs::write(dir.join(SCRIPT), SCRIPT_BODY)?;
        Ok(Self { pipe, dir })
    }

    pub(super) fn script(&self) -> PathBuf {
        self.dir.join(SCRIPT)
    }

    /// Wait for a URL with `scheme`, given in lower case, ignoring any other
    /// line.
    pub(super) fn wait(&self, scheme: &str, deadline: Option<Instant>) -> Result<Url, Error> {
        let mut pending = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            loop {
                match (&self.pipe).read(&mut chunk) {
                    Ok(0) => unreachable!("end-of-file on a pipe this process writes to"),
                    Ok(n) => pending.extend_from_slice(&chunk[..n]),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) => return Err(platform("reading the callback pipe")(error)),
                }
            }
            while let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = pending.drain(..=end).collect();
                if let Some(url) = matching_url(&line[..end], scheme) {
                    return Ok(url);
                }
            }

            let timeout = match deadline {
                None => None,
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(Error::TimedOut);
                    }
                    Some(
                        Timespec::try_from(remaining)
                            .expect("the time between two instants fits in a timespec"),
                    )
                }
            };
            let mut fds = [PollFd::new(&self.pipe, PollFlags::IN)];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(error) => return Err(platform("waiting on the callback pipe")(error)),
            }
        }
    }
}

impl Drop for CallbackPipe {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn matching_url(line: &[u8], scheme: &str) -> Option<Url> {
    let url = Url::parse(std::str::from_utf8(line).ok()?).ok()?;
    // Parsing lowercases the scheme.
    (url.scheme() == scheme).then_some(url)
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    fn deliver(pipe: &CallbackPipe, url: &str) {
        let status = Command::new("/bin/sh")
            .arg(pipe.script())
            .arg(url)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn soon() -> Option<Instant> {
        Some(Instant::now() + Duration::from_secs(5))
    }

    #[test]
    fn matches_only_the_callback_scheme() {
        assert!(matching_url(b"myapp://cb?code=1", "myapp").is_some());
        assert!(matching_url(b"MyApp://cb", "myapp").is_some());
        assert!(matching_url(b"other://cb", "myapp").is_none());
        assert!(matching_url(b"not a url", "myapp").is_none());
        assert!(matching_url(b"\xff", "myapp").is_none());
    }

    #[test]
    fn the_script_delivers_through_the_pipe() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        deliver(&pipe, "other://ignored");
        deliver(&pipe, "myapp://cb?code=1&state=a b");
        assert_eq!(
            pipe.wait("myapp", soon()).unwrap().as_str(),
            "myapp://cb?code=1&state=a%20b"
        );
    }

    #[test]
    fn waits_for_a_delivery_that_arrives_later() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        let script = pipe.script();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            Command::new("/bin/sh")
                .arg(script)
                .arg("myapp://late")
                .status()
                .unwrap()
        });
        assert_eq!(pipe.wait("myapp", soon()).unwrap().as_str(), "myapp://late");
        assert!(writer.join().unwrap().success());
    }

    #[test]
    fn times_out_without_a_delivery() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        let deadline = Some(Instant::now() + Duration::from_millis(100));
        assert!(matches!(pipe.wait("myapp", deadline), Err(Error::TimedOut)));
    }
}
