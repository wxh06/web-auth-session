//! `ASWebAuthenticationSession`, via `frust-auth-session`, hosted on a
//! command-line process's main thread.
//!
//! frust assumes an app that already runs an AppKit event loop and owns a
//! window. A command-line process has neither, so this module supplies both
//! for the length of one session: it launches `NSApplication`, creates an
//! anchor window, and pumps events while polling frust's future.

use std::cell::Cell;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use frust_auth_session::{AuthSession, AuthSessionError, AuthSessionOutcome, AuthSessionRequest};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEventMask, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize};
use url::Url;

use crate::{Error, WebAuthSession};

/// How long one event-loop turn may wait for an event. frust resolves its
/// future from a main-queue block, which wakes no event wait, so this also
/// bounds how late a finished session is noticed.
const POLL_INTERVAL_SECS: f64 = 0.05;

thread_local! {
    static LAUNCHED: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn start(session: WebAuthSession) -> Result<Url, Error> {
    let mtm = MainThreadMarker::new().ok_or(Error::NotMainThread)?;
    let app = NSApplication::sharedApplication(mtm);
    launch(&app);
    // frust looks the anchor up through `NSApplication.windows`, so it only
    // has to exist while the session starts; holding it to the end keeps the
    // session's presentation context valid throughout.
    let _anchor = Anchor::new(mtm);

    let deadline = session.deadline();
    let request = AuthSessionRequest::custom_scheme(session.url.as_str(), session.callback_scheme)
        .ephemeral(session.ephemeral);
    let (future, cancel) = AuthSession::start_with_cancel(request);
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    let mut timed_out = false;

    let outcome = loop {
        if let Poll::Ready(outcome) = future.as_mut().poll(&mut cx) {
            break outcome;
        }
        if !timed_out && deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            // Resolves the future as `Cancelled` straight away; the next poll
            // picks that up.
            cancel.cancel();
            timed_out = true;
            continue;
        }
        pump(&app, POLL_INTERVAL_SECS);
    };
    // frust sends `-cancel` and releases the session from main-queue blocks
    // queued after the future resolves. One more turn runs them, so the
    // browser window is gone before the caller moves on.
    pump(&app, 0.0);

    match outcome {
        Ok(AuthSessionOutcome::Callback(callback)) => Url::parse(&callback)
            .map_err(|_| Error::Platform("the callback URL could not be parsed".to_owned())),
        Ok(AuthSessionOutcome::Cancelled) if timed_out => Err(Error::TimedOut),
        Ok(AuthSessionOutcome::Cancelled) => Err(Error::Cancelled),
        Ok(_) => unreachable!("frust-auth-session 0.6.7 has no other outcome"),
        Err(AuthSessionError::InvalidUrl) => Err(Error::InvalidRequest),
        Err(AuthSessionError::Busy) => Err(Error::Busy),
        // frust's messages never contain the URL.
        Err(error) => Err(Error::Platform(error.to_string())),
    }
}

/// Make the process a faceless AppKit app, without disturbing one that is
/// already a GUI app.
fn launch(app: &NSApplication) {
    // A process without a bundle starts out `Prohibited`, which cannot
    // present the session. `Accessory` can, and still shows no Dock icon.
    if app.activationPolicy() == NSApplicationActivationPolicy::Prohibited {
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    }
    if !app.isRunning() && !LAUNCHED.replace(true) {
        app.finishLaunching();
    }
}

/// Run one event-loop turn, waiting up to `wait_secs` for an event. This also
/// drains the main dispatch queue that frust works on.
fn pump(app: &NSApplication, wait_secs: f64) {
    let until = NSDate::dateWithTimeIntervalSinceNow(wait_secs);
    // SAFETY: `NSDefaultRunLoopMode` is a valid mode for the main thread's
    // run loop, and the dequeued event goes straight back to AppKit.
    let event = unsafe {
        app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&until),
            NSDefaultRunLoopMode,
            true,
        )
    };
    if let Some(event) = event {
        app.sendEvent(&event);
    }
}

/// The window `ASWebAuthenticationSession` presents relative to. It is never
/// shown: the browser draws the session in its own window.
struct Anchor(Retained<NSWindow>);

impl Anchor {
    fn new(mtm: MainThreadMarker) -> Self {
        // SAFETY: the designated initializer on a fresh allocation, with a
        // valid frame, style and backing type.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1.0, 1.0)),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: with `Retained` owning the window, AppKit must not also
        // release it on `close`.
        unsafe { window.setReleasedWhenClosed(false) };
        Self(window)
    }
}

impl Drop for Anchor {
    fn drop(&mut self) {
        self.0.close();
    }
}
