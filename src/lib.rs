#![doc = include_str!("../README.md")]

use std::fmt;
use std::time::{Duration, Instant};

mod cancel;
#[cfg(any(target_os = "linux", windows))]
mod common;
mod error;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

pub use cancel::CancelHandle;
pub use error::Error;
#[doc(no_inline)]
pub use url::Url;

/// One authentication session: a URL to open and the scheme whose redirect
/// ends it.
pub struct WebAuthSession {
    url: Url,
    callback_scheme: String,
    ephemeral: bool,
    timeout: Option<Duration>,
    cancel: CancelHandle,
}

impl WebAuthSession {
    /// A session that opens `url` and completes on the first navigation to
    /// `callback_scheme` (the scheme alone, e.g. `msauth`, not a full
    /// redirect URI). Schemes are case-insensitive, and it is kept in lower
    /// case, the only form macOS accepts.
    pub fn new(url: Url, callback_scheme: impl Into<String>) -> Self {
        Self {
            url,
            callback_scheme: callback_scheme.into().to_ascii_lowercase(),
            ephemeral: false,
            timeout: None,
            cancel: CancelHandle::new(),
        }
    }

    /// Use a private browser session that neither sees nor keeps the
    /// browser's cookies. Defaults to `false`, which shares the user's
    /// existing sign-in. Only macOS honours it.
    pub fn prefers_ephemeral_web_browser_session(mut self, ephemeral: bool) -> Self {
        self.ephemeral = ephemeral;
        self
    }

    /// Give up with [`Error::TimedOut`] after `timeout`. By default the
    /// session waits until the user finishes or, where that can be detected,
    /// cancels.
    ///
    /// On macOS the browser window is closed. Elsewhere it stays open, and a
    /// callback arriving later goes to whatever handled the scheme before, if
    /// anything.
    ///
    /// On macOS the system first asks whether the app may use the site to
    /// sign in. That prompt belongs to a system process and survives the
    /// cancellation, and even this process exiting. If the timeout fires
    /// before the user answers and they later choose to continue, the
    /// browser opens a sign-in page whose result reaches no one.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// A handle to cancel the session with, such as on Ctrl-C, while
    /// [`start`](Self::start) blocks.
    pub fn cancel_handle(&self) -> CancelHandle {
        self.cancel.clone()
    }

    /// Run the session and return the callback URL, blocking until it ends.
    pub fn start(self) -> Result<Url, Error> {
        if self.url.scheme() != "https" || !is_valid_scheme(&self.callback_scheme) {
            return Err(Error::InvalidRequest);
        }
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        #[cfg(target_os = "macos")]
        return macos::start(self);
        #[cfg(target_os = "linux")]
        return linux::start(self);
        #[cfg(windows)]
        return windows::start(self);
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        return Err(Error::Unsupported);
    }

    /// When the timeout runs out; `None` for no timeout, or one too long to
    /// represent.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    fn deadline(&self) -> Option<Instant> {
        Instant::now().checked_add(self.timeout?)
    }
}

/// RFC 3986 `scheme`, in lower case, minus schemes the browser handles
/// itself: a callback to one of those never reaches the session, and
/// registering a handler for `http` or `https` would catch the sign-in page
/// itself.
fn is_valid_scheme(scheme: &str) -> bool {
    let mut chars = scheme.chars();
    let starts_alpha = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let rest_valid = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let reserved = [
        "http",
        "https",
        "file",
        "about",
        "data",
        "javascript",
        "blob",
    ]
    .contains(&scheme);
    starts_alpha && rest_valid && !reserved
}

/// A clone is a separate session with a [`CancelHandle`] of its own, so a
/// session kept as a template can be cloned for each attempt.
impl Clone for WebAuthSession {
    fn clone(&self) -> Self {
        Self {
            url: self.url.clone(),
            callback_scheme: self.callback_scheme.clone(),
            ephemeral: self.ephemeral,
            timeout: self.timeout,
            cancel: CancelHandle::new(),
        }
    }
}

impl fmt::Debug for WebAuthSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL can carry provider state, so it is left out.
        f.debug_struct("WebAuthSession")
            .field("callback_scheme", &self.callback_scheme)
            .field("ephemeral", &self.ephemeral)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowercases_the_scheme() {
        let url = Url::parse("https://idp.example/authorize").unwrap();
        assert_eq!(WebAuthSession::new(url, "MyApp").callback_scheme, "myapp");
    }

    #[test]
    fn debug_omits_url() {
        let url = Url::parse("https://idp.example/authorize?state=SECRET").unwrap();
        let rendered = format!("{:?}", WebAuthSession::new(url, "myapp"));
        assert!(!rendered.contains("SECRET"), "{rendered}");
        assert!(!rendered.contains("idp.example"), "{rendered}");
        assert!(rendered.contains("myapp"), "{rendered}");
    }

    #[test]
    fn validates_schemes() {
        assert!(is_valid_scheme("msauth"));
        assert!(is_valid_scheme("com.example.app+x-1"));
        assert!(!is_valid_scheme(""));
        assert!(!is_valid_scheme("1app"));
        assert!(!is_valid_scheme("my app"));
        assert!(!is_valid_scheme("https"));
        assert!(!is_valid_scheme("about"));
    }

    #[test]
    fn rejects_bad_requests() {
        let session =
            |url: &str, scheme: &str| WebAuthSession::new(Url::parse(url).unwrap(), scheme).start();
        assert!(matches!(
            session("http://idp.example/", "myapp"),
            Err(Error::InvalidRequest)
        ));
        assert!(matches!(
            session("https://idp.example/", "HTTPS"),
            Err(Error::InvalidRequest)
        ));
    }

    #[test]
    fn a_session_cancelled_before_it_starts_presents_nothing() {
        let url = Url::parse("https://idp.example/authorize").unwrap();
        let session = WebAuthSession::new(url, "myapp");
        session.cancel_handle().cancel();
        let result = session.start();
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    }

    #[test]
    fn a_clone_is_not_cancelled_with_its_original() {
        let url = Url::parse("https://idp.example/authorize").unwrap();
        let session = WebAuthSession::new(url, "myapp");
        session.cancel_handle().cancel();
        assert!(!session.clone().cancel.is_cancelled());
    }

    // On Linux and Windows a valid request really registers a handler and
    // opens a browser, so those are covered by their backends' own tests.
    #[cfg(not(any(target_os = "linux", windows)))]
    #[test]
    fn start_fails_fast_without_presenting_anything() {
        let url = Url::parse("https://idp.example/authorize").unwrap();
        let result = WebAuthSession::new(url, "myapp").start();
        // The test harness runs each test on a worker thread, never the main
        // one, so this exercises the guard rather than presenting any UI.
        #[cfg(target_os = "macos")]
        assert!(matches!(result, Err(Error::NotMainThread)), "{result:?}");
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(result, Err(Error::Unsupported)), "{result:?}");
    }
}
