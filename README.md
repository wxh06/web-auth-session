# web-auth-session

Open a URL in the user's browser and get back the first redirect to a
custom URL scheme: a cross-platform take on Apple's
[`ASWebAuthenticationSession`](https://developer.apple.com/documentation/authenticationservices/aswebauthenticationsession).

It is meant for native and command-line apps whose identity provider only
accepts a custom-scheme redirect, such as `msauth://…`. The sign-in happens
in the user's own browser, so existing sessions, saved passwords and
passkeys keep working.

The crate does not speak OAuth. PKCE, `state` and the token exchange stay
with the caller.

## Usage

```rust,no_run
use std::time::Duration;
use web_auth_session::WebAuthSession;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = "https://login.example.com/authorize?client_id=…&redirect_uri=myapp://callback".parse()?;
    let callback = WebAuthSession::new(url, "myapp")
        .timeout(Duration::from_secs(300))
        .start()?;
    // e.g. myapp://callback?code=…&state=…
    Ok(())
}
```

To end a session early, such as on Ctrl-C, call
[`cancel`](CancelHandle::cancel) on its
[`cancel_handle`](WebAuthSession::cancel_handle) from another thread.
[`start`](WebAuthSession::start) then cleans up and returns
[`Error::Cancelled`](Error::Cancelled).

To try it:

```sh
cargo run --example authenticate -- '<url>' <scheme> [timeout-secs]
```

## Platform support

Supported on macOS, Linux and Windows. On every other platform,
[`start`](WebAuthSession::start) returns
[`Error::Unsupported`](Error::Unsupported).

### macOS

- Call [`start`](WebAuthSession::start) on the main thread. It runs the
  AppKit event loop while it waits.
- The system asks the user to allow the sign-in, then opens it in the
  default browser if that browser supports authentication sessions.
- The sign-in window may open on another Space, so users may need a hint
  that a sign-in page is waiting for them in the browser.

### Linux

- A handler for the scheme exists only while
  [`start`](WebAuthSession::start) runs. Its entry stays in
  `mimeapps.list`, where it is skipped once the handler is gone. If the
  process is killed first, the next session for the scheme removes it.
- Browsers ask before opening it, and if another app also handles the
  scheme, the desktop may offer a choice, with this one preselected.
  Chromium may refuse when nothing in the redirect chain was a user
  action. Sign-in pages that require a click, such as Entra with
  `prompt=select_account`, are the reliable case.
- A closed browser tab cannot be detected, so set a timeout.
- Only one session per scheme can run at a time. Another one gets
  [`Error::Busy`](Error::Busy).
- Under WSL, browsers hand the callback to Windows, so
  [`start`](WebAuthSession::start) returns
  [`Error::Unsupported`](Error::Unsupported) while Windows interop is on.

Tested on GNOME and KDE Plasma, with Chromium and Firefox, including their
snap packages.

### Windows

- A handler for the scheme is registered for the user only while
  [`start`](WebAuthSession::start) runs. One that another app registered
  for the user is set aside and put back afterwards. If the process is
  killed first, the next session for the scheme puts it back.
- The handler is a script that Windows Script Host runs without showing a
  window. Where Windows Script Host is disabled,
  [`start`](WebAuthSession::start) fails with
  [`Error::Platform`](Error::Platform).
- If the user picked another app for the scheme in Windows Settings, that
  app gets the callback instead.
- Browsers ask before opening it, naming the calling program. A closed
  browser tab cannot be detected, so set a timeout.
- Only one session per scheme can run at a time. Another one gets
  [`Error::Busy`](Error::Busy).
