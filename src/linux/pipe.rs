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
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{CWD, Mode, OFlags, mkfifoat, open};
use rustix::io::Errno;
use url::Url;

use crate::common::{matching_url, platform, remaining, remove_stale_dir};
use crate::{CancelHandle, Error};

/// The script writes to this name.
const PIPE: &str = "callback";
const SCRIPT: &str = "deliver";
const SCRIPT_BODY: &str = include_str!("deliver.sh");

pub(super) struct CallbackPipe {
    pipe: File,
    dir: PathBuf,
}

impl CallbackPipe {
    /// Create `dir`, readable only by this user.
    pub(super) fn create(dir: &Path) -> io::Result<Self> {
        remove_stale_dir(dir)?;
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
    pub(super) fn wait(
        &self,
        scheme: &str,
        deadline: Option<Instant>,
        cancel: &CancelHandle,
    ) -> Result<Url, Error> {
        let writer = self
            .pipe
            .try_clone()
            .map_err(platform("opening the callback pipe"))?;
        // An empty line matches no scheme. If the pipe is too full to take
        // it, what fills it wakes the wait instead.
        let _on_cancel = cancel.on_cancel(move || {
            let _ = (&writer).write_all(b"\n");
        });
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
                let text = std::str::from_utf8(&line[..end]).ok();
                if let Some(url) = text.and_then(|text| matching_url(text, scheme)) {
                    return Ok(url);
                }
            }
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }

            let timeout = remaining(deadline)?.map(|remaining| {
                Timespec::try_from(remaining)
                    .expect("the time between two instants fits in a timespec")
            });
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    fn deliver(pipe: &CallbackPipe, url: impl AsRef<OsStr>) {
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

    fn wait(pipe: &CallbackPipe, deadline: Option<Instant>) -> Result<Url, Error> {
        pipe.wait("myapp", deadline, &CancelHandle::new())
    }

    #[test]
    fn the_script_delivers_through_the_pipe() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        deliver(&pipe, "other://ignored");
        deliver(&pipe, OsStr::from_bytes(b"\xff"));
        deliver(&pipe, "myapp://cb?code=1&state=a b");
        assert_eq!(
            wait(&pipe, soon()).unwrap().as_str(),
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
        assert_eq!(wait(&pipe, soon()).unwrap().as_str(), "myapp://late");
        assert!(writer.join().unwrap().success());
    }

    #[test]
    fn times_out_without_a_delivery() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        let deadline = Some(Instant::now() + Duration::from_millis(100));
        assert!(matches!(wait(&pipe, deadline), Err(Error::TimedOut)));
    }

    #[test]
    fn a_cancel_from_another_thread_ends_the_wait() {
        let parent = tempfile::tempdir().unwrap();
        let pipe = CallbackPipe::create(&parent.path().join("pipe")).unwrap();
        let cancel = CancelHandle::new();
        let canceller = cancel.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            canceller.cancel();
        });
        let result = pipe.wait("myapp", soon(), &cancel);
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        thread.join().unwrap();
    }
}
