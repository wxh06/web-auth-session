use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

/// Cancels the session it came from, from any thread. A clone of that
/// session has a handle of its own.
///
/// [`WebAuthSession::start`](crate::WebAuthSession::start) then returns
/// [`Error::Cancelled`](crate::Error::Cancelled) and cleans up as it does
/// when the session ends any other way. Cancelling before the session starts
/// keeps it from opening the browser; cancelling after it ended does
/// nothing.
#[derive(Clone)]
pub struct CancelHandle(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    cancelled: bool,
    /// Wakes the running session's wait, while it has one.
    wake: Option<Box<dyn Fn() + Send>>,
}

impl CancelHandle {
    pub(crate) fn new() -> Self {
        Self(Arc::default())
    }

    /// Cancel the session.
    pub fn cancel(&self) {
        let mut state = self.lock();
        state.cancelled = true;
        // Called under the lock, so the session cannot finish and release
        // what `wake` signals while it runs.
        if let Some(wake) = &state.wake {
            wake();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Call `wake` on [`cancel`](Self::cancel) until the returned guard is
    /// dropped. The session checks [`is_cancelled`](Self::is_cancelled)
    /// after registering and after each wake.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux", windows)),
        allow(dead_code)
    )]
    pub(crate) fn on_cancel(&self, wake: impl Fn() + Send + 'static) -> OnCancel<'_> {
        self.lock().wake = Some(Box::new(wake));
        OnCancel(self)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no wake function panics")
    }
}

impl fmt::Debug for CancelHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelHandle")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

pub(crate) struct OnCancel<'a>(&'a CancelHandle);

impl Drop for OnCancel<'_> {
    fn drop(&mut self) {
        self.0.lock().wake = None;
    }
}
