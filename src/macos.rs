//! `ASWebAuthenticationSession`, via `frust-auth-session`, hosted on a
//! command-line process's main thread.
//!
//! frust assumes an app that already runs an AppKit event loop and owns a
//! window. A command-line process has neither, so this module supplies both
//! for the length of one session: it launches `NSApplication`, creates an
//! anchor window, and pumps events until frust's future completes.

use std::cell::Cell;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Instant;

use dispatch2::DispatchQueue;
use frust_auth_session::{AuthSession, AuthSessionError, AuthSessionOutcome, AuthSessionRequest};
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSEvent, NSEventMask,
    NSEventModifierFlags, NSEventType, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSPoint, NSRect, NSSize};
use url::Url;

use crate::{Error, WebAuthSession};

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
    let (future, dismiss) = AuthSession::start_with_cancel(request);
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(PostEvent));
    let mut cx = Context::from_waker(&waker);
    let _on_cancel = session.cancel.on_cancel(post_event);

    let (outcome, timed_out) = loop {
        if let Poll::Ready(outcome) = future.as_mut().poll(&mut cx) {
            break (outcome, false);
        }
        let timed_out = deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if timed_out || session.cancel.is_cancelled() {
            dismiss.cancel();
            // As `Cancelled`, unless the callback got there first.
            let Poll::Ready(outcome) = future.as_mut().poll(&mut cx) else {
                unreachable!("cancelling resolves the session's future at once");
            };
            break (outcome, timed_out);
        }
        // Recomputed each turn: `NSDate` follows the wall clock, which runs
        // on while the Mac sleeps and `Instant` does not.
        let until = deadline.map_or_else(NSDate::distantFuture, |deadline| {
            NSDate::dateWithTimeIntervalSinceNow(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64(),
            )
        });
        pump(&app, &until);
    };
    // frust sends `-cancel` and releases the session from main-queue blocks
    // queued after the future resolves. One more turn runs them, so the
    // browser window is gone before the caller moves on.
    pump(&app, &NSDate::now());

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

/// Run one event-loop turn, waiting until `until` for an event. This also
/// drains the main dispatch queue that frust works on.
fn pump(app: &NSApplication, until: &NSDate) {
    // SAFETY: `NSDefaultRunLoopMode` is a valid mode for the main thread's
    // run loop, and the dequeued event goes straight back to AppKit.
    let event = unsafe {
        app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(until),
            NSDefaultRunLoopMode,
            true,
        )
    };
    if let Some(event) = event {
        app.sendEvent(&event);
    }
}

/// Wakes [`pump`] once frust resolves the future. frust does that from the
/// session's completion block, and running a block posts no event, so the
/// event wait would otherwise sleep on until its deadline.
struct PostEvent;

impl Wake for PostEvent {
    fn wake(self: Arc<Self>) {
        post_event();
    }
}

/// Post an event for [`pump`] to return on, from any thread: Apple does not
/// say which thread the completion block runs on, and a
/// [`CancelHandle`](crate::CancelHandle) can be used from any.
fn post_event() {
    DispatchQueue::main().exec_async(|| {
        let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::ApplicationDefined,
            NSPoint::ZERO,
            NSEventModifierFlags::empty(),
            0.0,
            0,
            None,
            0,
            0,
            0,
        )
        .expect("an application-defined event needs nothing that can be missing");
        NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
    });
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
