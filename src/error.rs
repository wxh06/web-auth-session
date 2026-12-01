/// Why [`WebAuthSession::start`](crate::WebAuthSession::start) returned no
/// callback URL.
///
/// No message ever includes the request or callback URL: either can carry an
/// authorization code or other provider state that must not reach a log.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The session was cancelled through its
    /// [`CancelHandle`](crate::CancelHandle), or, on macOS, the user
    /// dismissed the browser window or declined to continue.
    #[error("the authentication session was cancelled")]
    Cancelled,
    /// No callback arrived within the configured timeout.
    #[error("timed out waiting for the callback")]
    TimedOut,
    /// macOS only: the session was started off the main thread.
    #[error("the authentication session must be started on the main thread")]
    NotMainThread,
    /// Another session is still running: on macOS, any in this process; on
    /// Linux and Windows, one for the same callback scheme.
    #[error("another authentication session is already running")]
    Busy,
    /// The URL is not an absolute `https` URL, or the callback scheme is not
    /// a valid custom scheme.
    #[error("the URL must be https and the callback scheme a valid custom scheme")]
    InvalidRequest,
    /// This platform has no backend. That includes WSL while it can run
    /// Windows programs: browsers there hand the callback to Windows.
    #[error("authentication sessions are not supported on this platform")]
    Unsupported,
    /// The platform reported a failure.
    #[error("platform error: {0}")]
    Platform(String),
}
