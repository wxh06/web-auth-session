//! Run one session from the command line and print the callback URL.
//!
//! ```sh
//! cargo run --example authenticate -- <url> <callback-scheme> [timeout-secs]
//! ```

use std::process::ExitCode;
use std::time::Duration;

use web_auth_session::{Url, WebAuthSession};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (url, scheme, timeout) = match args.as_slice() {
        [url, scheme] => (url, scheme, None),
        [url, scheme, secs] => match secs.parse() {
            Ok(secs) => (url, scheme, Some(Duration::from_secs(secs))),
            Err(_) => return usage(),
        },
        _ => return usage(),
    };
    let url = match Url::parse(url) {
        Ok(url) => url,
        Err(error) => {
            eprintln!("invalid URL: {error}");
            return ExitCode::from(2);
        }
    };

    let mut session = WebAuthSession::new(url, scheme);
    if let Some(timeout) = timeout {
        session = session.timeout(timeout);
    }
    let cancel = session.cancel_handle();
    ctrlc::set_handler(move || cancel.cancel()).expect("no other Ctrl-C handler is set");
    match session.start() {
        Ok(callback) => {
            println!("{callback}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: authenticate <url> <callback-scheme> [timeout-secs]");
    ExitCode::from(2)
}
