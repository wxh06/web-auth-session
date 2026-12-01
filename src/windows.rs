//! Windows: make a `wscript.exe` script the `<scheme>` URL handler for the
//! length of one session.
//!
//! The handler is `HKCU\Software\Classes\<scheme>`, which takes precedence
//! over a machine-wide registration under `HKLM` and lets it apply again
//! once deleted. A key that something else wrote there is renamed aside for
//! the session and renamed back afterwards, or by the next session for the
//! scheme if this one is killed.
//!
//! The script writes the URL into a new file in a directory private to the
//! session, and the session waits for the directory to change. `wscript.exe`
//! opens no console window, so nothing flashes when the browser launches it,
//! and the caller's own executable stays out of the registration.
//!
//! A lock file per scheme keeps the key and the directory to one session at
//! a time; a second session gets [`Error::Busy`].

use std::fs;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, HandleOrNull, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

use url::Url;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FindCloseChangeNotification, FindFirstChangeNotificationW,
    FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::common::{
    NAME, handler_name, lock, matching_url, platform, remaining, remove_stale_dir,
};
use crate::{CancelHandle, Error, WebAuthSession};

pub(crate) fn start(session: WebAuthSession) -> Result<Url, Error> {
    run(&session, |url| webbrowser::open(url.as_str()))
}

/// [`start`], opening the session's URL with `open`. On Windows the
/// `webbrowser` crate always starts the real default browser, so this is
/// where tests put a stand-in.
fn run(session: &WebAuthSession, open: impl FnOnce(&Url) -> io::Result<()>) -> Result<Url, Error> {
    if script_host_disabled() {
        return Err(Error::Platform(
            "Windows Script Host is disabled, so the handler cannot run".to_owned(),
        ));
    }
    let scheme = &session.callback_scheme;
    let private = private_dir()?;

    let _lock = lock(&private.join(format!("{scheme}.lock")))?;
    let inbox = Inbox::create(&private.join(scheme))
        .map_err(platform("creating the callback directory"))?;
    let system_root =
        std::env::var("SystemRoot").map_err(platform("finding the Windows directory"))?;
    let command = command(&system_root, &inbox.script()).ok_or_else(|| {
        Error::Platform("the callback directory's path cannot go in a command line".to_owned())
    })?;
    let _handler =
        Handler::install(scheme, &command).map_err(platform("registering the handler"))?;

    open(&session.url).map_err(platform("opening the browser"))?;
    inbox.wait(scheme, session.deadline(), &session.cancel)
}

/// Where the lock files and the callback directories go.
fn private_dir() -> Result<PathBuf, Error> {
    let local = dirs::data_local_dir()
        .ok_or_else(|| Error::Platform("no local application data directory".to_owned()))?;
    Ok(local.join(NAME))
}

const SCRIPT_HOST_SETTINGS: &str = r"Software\Microsoft\Windows Script Host\Settings";

/// Whether policy keeps `wscript.exe` from running scripts. It then neither
/// runs the script nor exits, and the session would wait for a callback that
/// never comes. A machine-wide `0` counts even where the user's own setting
/// would override it.
fn script_host_disabled() -> bool {
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .any(|root| {
            RegKey::predef(root)
                .open_subkey(SCRIPT_HOST_SETTINGS)
                .and_then(|settings| settings.get_value::<String, _>("Enabled"))
                .is_ok_and(|enabled| enabled == "0")
        })
}

/// The handler's command line, or `None` for a script path that is not
/// Unicode or has `%`, which the shell would take for a parameter like
/// `%1`.
///
/// `wscript.exe` is given in full: a bare name would be looked up in the
/// browser's own directory first.
fn command(system_root: &str, script: &Path) -> Option<String> {
    let script = script.to_str().filter(|script| !script.contains('%'))?;
    Some(format!(
        r#""{system_root}\System32\wscript.exe" //B //E:jscript "{script}" "%1""#
    ))
}

const CLASSES: &str = r"Software\Classes";
/// A value on the scheme's key that marks it as this crate's.
const MARKER: &str = NAME;

/// The scheme's key, put back the way it was on drop.
struct Handler {
    classes: RegKey,
    scheme: String,
}

impl Handler {
    fn install(scheme: &str, command: &str) -> io::Result<Self> {
        let (classes, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(CLASSES)?;
        let handler = Self {
            classes,
            scheme: scheme.to_owned(),
        };
        handler.restore()?;
        match handler.classes.rename_subkey(scheme, backup(scheme)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }

        let (key, _) = handler.classes.create_subkey(scheme)?;
        key.set_value(MARKER, &"")?;
        key.set_value("", &format!("URL:{scheme}"))?;
        key.set_value("URL Protocol", &"")?;
        let (open, _) = key.create_subkey(r"shell\open")?;
        // What a browser names when asking whether to open the handler,
        // instead of "Microsoft Windows Based Script Host".
        open.set_value("FriendlyAppName", &handler_name())?;
        open.create_subkey("command")?.0.set_value("", &command)?;
        Ok(handler)
    }

    /// Delete this crate's key for the scheme and put back what was there
    /// before, if anything, including after a session that was killed.
    fn restore(&self) -> io::Result<()> {
        let ours = self
            .classes
            .open_subkey(&self.scheme)
            .is_ok_and(|key| key.get_raw_value(MARKER).is_ok());
        if ours {
            self.classes.delete_subkey_all(&self.scheme)?;
        }
        match self
            .classes
            .rename_subkey(backup(&self.scheme), &self.scheme)
        {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Where a key that something else wrote for `scheme` waits out the session.
/// A rename, unlike a copy, leaves no state in which the key is half moved.
fn backup(scheme: &str) -> String {
    format!("{scheme}.{NAME}-backup")
}

const SCRIPT: &str = "deliver.js";
const SCRIPT_BODY: &str = include_str!("windows/deliver.js");
/// The extension the script gives a delivered URL's file once it is
/// complete.
const DELIVERED: &str = "url";

/// The directory the script delivers into, removed on drop.
struct Inbox {
    dir: PathBuf,
    /// Signalled when a file in `dir` is created, renamed or deleted.
    changes: HANDLE,
}

impl Inbox {
    fn create(dir: &Path) -> io::Result<Self> {
        remove_stale_dir(dir)?;
        fs::create_dir_all(dir)?;
        fs::write(dir.join(SCRIPT), SCRIPT_BODY)?;
        let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `path` is a NUL-terminated wide string.
        let changes =
            unsafe { FindFirstChangeNotificationW(path.as_ptr(), 0, FILE_NOTIFY_CHANGE_FILE_NAME) };
        if changes == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            dir: dir.to_owned(),
            changes,
        })
    }

    fn script(&self) -> PathBuf {
        self.dir.join(SCRIPT)
    }

    /// Wait for a URL with `scheme`, given in lower case, ignoring any other.
    fn wait(
        &self,
        scheme: &str,
        deadline: Option<Instant>,
        cancel: &CancelHandle,
    ) -> Result<Url, Error> {
        // SAFETY: an unnamed manual-reset event, initially unset, with
        // default security.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        // SAFETY: `raw` is null or a new handle that nothing else owns.
        let cancelled = OwnedHandle::try_from(unsafe { HandleOrNull::from_raw_handle(raw) })
            .map_err(|_| platform("waiting for the callback")(io::Error::last_os_error()))?;
        let signal = cancelled
            .try_clone()
            .map_err(platform("waiting for the callback"))?;
        let _on_cancel = cancel.on_cancel(move || {
            // SAFETY: `signal` is an open event handle.
            unsafe { SetEvent(signal.as_raw_handle()) };
        });
        let handles = [self.changes, cancelled.as_raw_handle()];
        loop {
            // The handle was created with the directory, and is rearmed
            // below before the directory is read again, so no delivery can
            // land unseen between a read and a wait.
            if let Some(url) = self
                .take(scheme)
                .map_err(platform("reading the callback directory"))?
            {
                return Ok(url);
            }
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let timeout = match remaining(deadline)? {
                None => INFINITE,
                // Rounded up, so the wait does not end just short of the
                // deadline; a wait too long for the API is cut short and
                // resumed.
                Some(left) => u32::try_from(left.as_millis() + 1)
                    .unwrap_or(INFINITE)
                    .min(INFINITE - 1),
            };
            // SAFETY: both handles stay open until this function returns.
            let ok = match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, timeout) } {
                // SAFETY: as above.
                WAIT_OBJECT_0 => (unsafe { FindNextChangeNotification(self.changes) }) != 0,
                // Cancelled or timed out: the checks above end the loop.
                woken => woken == WAIT_OBJECT_0 + 1 || woken == WAIT_TIMEOUT,
            };
            if !ok {
                return Err(platform("waiting for the callback")(
                    io::Error::last_os_error(),
                ));
            }
        }
    }

    /// Remove the delivered files, up to the first with a URL with `scheme`.
    fn take(&self, scheme: &str) -> io::Result<Option<Url>> {
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path
                .extension()
                .is_none_or(|extension| extension != DELIVERED)
            {
                continue;
            }
            let content = fs::read(&path)?;
            fs::remove_file(&path)?;
            if let Some(url) = decode(&content).and_then(|text| matching_url(&text, scheme)) {
                return Ok(Some(url));
            }
        }
        Ok(None)
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        // Closed first: the handle keeps the directory open.
        // SAFETY: `changes` is open and is not used again.
        unsafe { FindCloseChangeNotification(self.changes) };
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A delivered file's text, which the script writes as UTF-16 with a byte
/// order mark, so a URL keeps any character the browser left unescaped.
fn decode(bytes: &[u8]) -> Option<String> {
    let units: Vec<u16> = bytes
        .strip_prefix(&[0xFF, 0xFE])?
        .as_chunks()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    String::from_utf16(&units).ok()
}

// These run real sessions, so they write to the current user's registry and
// put it back afterwards. Each uses a scheme of its own, so they can run in
// parallel; one that fails may leave its `webauthtest-*` key behind.
#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    /// Open `url` through the shell, as a browser does.
    fn deliver(url: &str) -> io::Result<()> {
        let status = Command::new("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(url)
            .status()?;
        assert!(status.success());
        Ok(())
    }

    fn session(scheme: &str, timeout: Duration) -> WebAuthSession {
        WebAuthSession::new(Url::parse("https://idp.example/authorize").unwrap(), scheme)
            .timeout(timeout)
    }

    fn classes() -> RegKey {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(CLASSES)
            .unwrap()
    }

    fn command_of(scheme: &str) -> Option<String> {
        classes()
            .open_subkey(format!(r"{scheme}\shell\open\command"))
            .ok()?
            .get_value("")
            .ok()
    }

    fn inbox_dir(scheme: &str) -> PathBuf {
        private_dir().unwrap().join(scheme)
    }

    /// Nothing of the session is left: no key of ours, no backup, no inbox.
    fn assert_finished(scheme: &str) {
        let classes = classes();
        let ours = classes
            .open_subkey(scheme)
            .is_ok_and(|key| key.get_raw_value(MARKER).is_ok());
        assert!(!ours);
        assert!(classes.open_subkey(backup(scheme)).is_err());
        assert!(!inbox_dir(scheme).exists());
    }

    #[test]
    fn delivers_the_callback() {
        let scheme = "webauthtest-delivers";
        let callback = format!("{scheme}://callback/done?code=abc&state=x%20y");
        let url = run(&session(scheme, Duration::from_secs(20)), |_| {
            deliver(&callback)
        })
        .unwrap();
        assert_eq!(url.as_str(), callback);
        assert_finished(scheme);
        assert!(classes().open_subkey(scheme).is_err());
    }

    #[test]
    fn times_out() {
        let scheme = "webauthtest-times-out";
        let result = run(&session(scheme, Duration::from_millis(300)), |_| Ok(()));
        assert!(matches!(result, Err(Error::TimedOut)), "{result:?}");
        assert_finished(scheme);
    }

    #[test]
    fn a_cancel_from_another_thread_ends_the_session() {
        let scheme = "webauthtest-cancel";
        let session = session(scheme, Duration::from_secs(20));
        let cancel = session.cancel_handle();
        let mut canceller = None;
        let result = run(&session, |_| {
            canceller = Some(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                cancel.cancel();
            }));
            Ok(())
        });
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        canceller.unwrap().join().unwrap();
        assert_finished(scheme);
    }

    #[test]
    fn a_second_session_is_busy() {
        let scheme = "webauthtest-busy";
        let result = run(&session(scheme, Duration::from_millis(300)), |_| {
            let second = run(&session(scheme, Duration::from_millis(300)), |_| Ok(()));
            assert!(matches!(second, Err(Error::Busy)), "{second:?}");
            Ok(())
        });
        assert!(matches!(result, Err(Error::TimedOut)), "{result:?}");
        assert_finished(scheme);
    }

    #[test]
    fn puts_back_a_key_something_else_wrote() {
        let scheme = "webauthtest-previous";
        let (key, _) = classes().create_subkey(scheme).unwrap();
        key.set_value("URL Protocol", &"").unwrap();
        let (command, _) = key.create_subkey(r"shell\open\command").unwrap();
        command.set_value("", &r#""C:\other.exe" "%1""#).unwrap();

        let result = run(&session(scheme, Duration::from_millis(300)), |_| {
            let ours = command_of(scheme).unwrap();
            assert!(ours.contains("wscript.exe"), "{ours}");
            Ok(())
        });
        assert!(matches!(result, Err(Error::TimedOut)), "{result:?}");
        assert_eq!(command_of(scheme).unwrap(), r#""C:\other.exe" "%1""#);
        assert_finished(scheme);
        classes().delete_subkey_all(scheme).unwrap();
    }

    #[test]
    fn recovers_after_a_crash() {
        let scheme = "webauthtest-crash";
        // What a session killed while it ran leaves behind.
        let (backup, _) = classes()
            .create_subkey(format!(r"{}\shell\open\command", backup(scheme)))
            .unwrap();
        backup.set_value("", &"original").unwrap();
        let (stale, _) = classes().create_subkey(scheme).unwrap();
        stale.set_value(MARKER, &"").unwrap();
        fs::create_dir_all(inbox_dir(scheme)).unwrap();
        fs::write(inbox_dir(scheme).join("stale.url"), b"\xFF\xFE").unwrap();

        let callback = format!("{scheme}://callback/done");
        let url = run(&session(scheme, Duration::from_secs(20)), |_| {
            deliver(&callback)
        })
        .unwrap();
        assert_eq!(url.as_str(), callback);
        assert_eq!(command_of(scheme).unwrap(), "original");
        assert_finished(scheme);
        classes().delete_subkey_all(scheme).unwrap();
    }

    #[test]
    fn writes_the_command_line() {
        assert_eq!(
            command(r"C:\Windows", Path::new(r"C:\Users\a b\deliver.js")).unwrap(),
            r#""C:\Windows\System32\wscript.exe" //B //E:jscript "C:\Users\a b\deliver.js" "%1""#,
        );
        assert_eq!(
            command(r"C:\Windows", Path::new(r"C:\Users\50%\deliver.js")),
            None
        );
    }

    #[test]
    fn decodes_utf16_with_a_byte_order_mark() {
        assert_eq!(decode(b"\xFF\xFEa\0:\0\xE9\0").as_deref(), Some("a:\u{e9}"));
        assert_eq!(decode(b"a:b"), None);
    }
}
