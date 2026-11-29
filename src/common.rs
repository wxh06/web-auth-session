//! What the backends that register a handler for the scheme, Linux and
//! Windows, have in common.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::{Duration, Instant};

use url::Url;

use crate::Error;

/// Names the handlers, directories, lock files and registry keys this crate
/// owns.
pub(crate) const NAME: &str = env!("CARGO_PKG_NAME");

pub(crate) fn platform<E: std::fmt::Display>(context: &'static str) -> impl FnOnce(E) -> Error {
    move |error| Error::Platform(format!("{context}: {error}"))
}

/// The scheme's lock, held until the returned file is dropped or the process
/// exits, however it exits.
pub(crate) fn lock(path: &Path) -> Result<File, Error> {
    let open = || {
        fs::create_dir_all(path.parent().expect("the lock has a parent"))?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    };
    let file = open().map_err(platform("opening the session lock file"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::Busy),
        Err(TryLockError::Error(error)) => Err(platform("acquiring the session lock")(error)),
    }
}

/// Remove the session's directory if a killed session left it behind. The
/// caller holds the lock that keeps any other session out of it.
pub(crate) fn remove_stale_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// How long to keep waiting for the callback: `None` for no limit, or
/// [`Error::TimedOut`] once `deadline` has passed.
pub(crate) fn remaining(deadline: Option<Instant>) -> Result<Option<Duration>, Error> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(Error::TimedOut);
    }
    Ok(Some(remaining))
}

/// The name a browser may show when asking whether to open the handler: the
/// calling program's.
pub(crate) fn handler_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_stem()?.to_str().map(str::to_owned))
        .filter(|name| !name.chars().any(char::is_control))
        .unwrap_or_else(|| NAME.to_owned())
}

/// `text` as a URL with `scheme`, given in lower case.
pub(crate) fn matching_url(text: &str, scheme: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    // Parsing lowercases the scheme.
    (url.scheme() == scheme).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_only_the_callback_scheme() {
        assert!(matching_url("myapp://cb?code=1", "myapp").is_some());
        assert!(matching_url("MyApp://cb", "myapp").is_some());
        assert!(matching_url("other://cb", "myapp").is_none());
        assert!(matching_url("not a url", "myapp").is_none());
    }
}
