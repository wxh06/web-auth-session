//! End-to-end sessions on Linux, with a script standing in for the browser.
//!
//! Each scenario runs a session in a child process (this binary, run with
//! `--session`) with its own `HOME` and XDG directories, leaving the real
//! user's configuration alone. The stand-in browser opens the callback URL
//! through `xdg-open` or `gio open`, which launch the registered handler.
//! Needs xdg-utils and GLib's `gio`.

fn main() {
    #[cfg(target_os = "linux")]
    linux::main();
    #[cfg(not(target_os = "linux"))]
    println!("roundtrip: Linux only, skipped");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use tempfile::TempDir;
    use web_auth_session::{Url, WebAuthSession};

    const SCHEME: &str = "webauthtest";
    const CALLBACK: &str = "webauthtest://callback?code=abc&state=xyz";
    const DESKTOP_ID: &str = "web-auth-session-webauthtest.desktop";
    const ORIGINAL_MIMEAPPS: &str = "[Added Associations]\ntext/plain=editor.desktop;\n\n\
        [Default Applications]\nx-scheme-handler/webauthtest=other.desktop\ntext/html=browser.desktop\n";
    /// `ORIGINAL_MIMEAPPS` after a session, for good.
    const PREFERRED_MIMEAPPS: &str = "[Added Associations]\ntext/plain=editor.desktop;\n\
        x-scheme-handler/webauthtest=web-auth-session-webauthtest.desktop;\n\n\
        [Default Applications]\n\
        x-scheme-handler/webauthtest=web-auth-session-webauthtest.desktop;other.desktop;\n\
        text/html=browser.desktop\n";
    const SESSION_FLAG: &str = "--session";

    pub fn main() {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(SESSION_FLAG) {
            let timeout_ms = args
                .next()
                .expect("timeout")
                .parse()
                .expect("timeout in ms");
            run_session(Duration::from_millis(timeout_ms));
            return;
        }
        let scenarios: [(&str, fn()); 7] = [
            ("delivers_the_callback", delivers_the_callback),
            ("delivers_through_gio", delivers_through_gio),
            (
                "the_previous_default_applies_again",
                the_previous_default_applies_again,
            ),
            (
                "a_later_session_leaves_mimeapps_alone",
                a_later_session_leaves_mimeapps_alone,
            ),
            ("times_out", times_out),
            ("a_second_session_is_busy", a_second_session_is_busy),
            ("recovers_after_a_crash", recovers_after_a_crash),
        ];
        for (name, scenario) in scenarios {
            scenario();
            println!("test {name} ... ok");
        }
        println!("roundtrip: {} passed", scenarios.len());
    }

    /// Child side: one session, its outcome on stdout.
    fn run_session(timeout: Duration) {
        let url = Url::parse("https://idp.example/authorize").unwrap();
        match WebAuthSession::new(url, SCHEME).timeout(timeout).start() {
            Ok(url) => println!("ok {url}"),
            Err(error) => println!("err {error:?}"),
        }
    }

    struct Home {
        _root: TempDir,
        home: PathBuf,
        runtime: PathBuf,
    }

    impl Home {
        /// A home whose `mimeapps.list` is `ORIGINAL_MIMEAPPS`.
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            let runtime = root.path().join("run");
            for dir in [
                home.join(".config"),
                home.join(".local/share"),
                home.join(".local/state"),
                runtime.clone(),
            ] {
                fs::create_dir_all(dir).unwrap();
            }
            fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
            let home = Self {
                _root: root,
                home,
                runtime,
            };
            fs::write(home.mimeapps(), ORIGINAL_MIMEAPPS).unwrap();
            home
        }

        fn mimeapps(&self) -> PathBuf {
            self.home.join(".config/mimeapps.list")
        }

        fn desktop_file(&self) -> PathBuf {
            self.home.join(".local/share/applications").join(DESKTOP_ID)
        }

        fn mimeapps_content(&self) -> String {
            fs::read_to_string(self.mimeapps()).unwrap()
        }

        /// A stand-in browser running `body`; `$1` is the authorize URL.
        fn browser(&self, name: &str, body: &str) -> PathBuf {
            let path = self.home.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// `program` confined to this home.
        fn command(&self, program: impl AsRef<OsStr>) -> Command {
            let mut command = Command::new(program);
            // No desktop session variables, so xdg-open takes its generic
            // path through `mimeapps.list`. That path consults scheme
            // handlers only if `DISPLAY` is set, but never connects to it.
            command
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env("DISPLAY", ":0")
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", self.home.join(".config"))
                .env("XDG_DATA_HOME", self.home.join(".local/share"))
                .env("XDG_STATE_HOME", self.home.join(".local/state"))
                .env("XDG_RUNTIME_DIR", &self.runtime);
            command
        }

        fn spawn(&self, browser: &Path, timeout: Duration) -> Child {
            self.command(std::env::current_exe().unwrap())
                .arg(SESSION_FLAG)
                .arg(timeout.as_millis().to_string())
                .env("BROWSER", browser)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        }

        fn run(&self, browser: &Path, timeout: Duration) -> String {
            outcome(self.spawn(browser, timeout))
        }

        fn assert_delivers(&self, browser: &Path) {
            assert_eq!(
                self.run(browser, Duration::from_secs(10)),
                format!("ok {CALLBACK}")
            );
        }

        fn pipe_dir(&self) -> PathBuf {
            self.runtime.join("web-auth-session").join(SCHEME)
        }

        fn assert_finished(&self) {
            assert_eq!(self.mimeapps_content(), PREFERRED_MIMEAPPS);
            assert!(!self.desktop_file().exists(), "desktop entry left behind");
            assert!(!self.pipe_dir().exists(), "pipe directory left behind");
        }
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn outcome(child: Child) -> String {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "session process failed: {:?}",
            output.status
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn opens_callback() -> String {
        format!("exec xdg-open '{CALLBACK}'")
    }

    fn delivers_the_callback() {
        let home = Home::new();
        let browser = home.browser("browser", &opens_callback());
        home.assert_delivers(&browser);
        home.assert_finished();
    }

    /// GIO, which GNOME's `xdg-open` and Firefox use, must also recommend
    /// the handler: that list is what the desktop portal offers when a
    /// sandboxed browser opens the URL.
    fn delivers_through_gio() {
        let home = Home::new();
        let report = home.home.join("gio-mime");
        let browser = home.browser(
            "browser",
            &format!(
                "gio mime x-scheme-handler/{SCHEME} > '{}'\nexec gio open '{CALLBACK}'",
                report.display()
            ),
        );
        home.assert_delivers(&browser);
        let report = fs::read_to_string(report).unwrap();
        assert!(
            report.contains(&format!("Recommended applications:\n\t{DESKTOP_ID}\n")),
            "{report}"
        );
        home.assert_finished();
    }

    /// Once the session's desktop entry is gone, launchers skip its ID in
    /// `mimeapps.list`, and the scheme goes back to the user's own default.
    fn the_previous_default_applies_again() {
        let home = Home::new();
        let received = home.home.join("received");
        let other = home.browser("other", &format!("echo \"$1\" >> '{}'", received.display()));
        let applications = home.desktop_file().parent().unwrap().to_owned();
        fs::create_dir_all(&applications).unwrap();
        fs::write(
            applications.join("other.desktop"),
            format!(
                "[Desktop Entry]\nType=Application\nName=Other\nExec={} %u\n\
                 MimeType=x-scheme-handler/{SCHEME};\n",
                other.display()
            ),
        )
        .unwrap();
        let browser = home.browser("browser", &opens_callback());
        home.assert_delivers(&browser);
        home.assert_finished();

        for opener in [&["xdg-open"][..], &["gio", "open"]] {
            let status = home
                .command(opener[0])
                .args(&opener[1..])
                .arg(CALLBACK)
                .status()
                .unwrap();
            assert!(status.success(), "{opener:?} failed");
        }
        // `gio open` returns once the handler is launched, not finished.
        let expected = format!("{CALLBACK}\n{CALLBACK}\n");
        wait_until("the previous default ran twice", || {
            fs::read_to_string(&received).unwrap_or_default() == expected
        });
    }

    fn times_out() {
        let home = Home::new();
        let browser = home.browser("browser", "exit 0");
        assert_eq!(
            home.run(&browser, Duration::from_millis(300)),
            "err TimedOut"
        );
        home.assert_finished();
    }

    fn a_later_session_leaves_mimeapps_alone() {
        let home = Home::new();
        let browser = home.browser("browser", &opens_callback());
        // Writing replaces the file, so an unchanged inode means no write.
        let inode = || fs::metadata(home.mimeapps()).unwrap().ino();
        let mut inodes = Vec::new();
        for _ in 0..2 {
            home.assert_delivers(&browser);
            inodes.push(inode());
        }
        assert_eq!(inodes[0], inodes[1]);
        home.assert_finished();
    }

    fn a_second_session_is_busy() {
        let home = Home::new();
        let slow = home.browser("slow-browser", &format!("sleep 1\n{}", opens_callback()));
        let first = home.spawn(&slow, Duration::from_secs(10));
        wait_until("the first session registered", || {
            home.desktop_file().exists()
        });

        let idle = home.browser("idle-browser", "exit 0");
        assert_eq!(home.run(&idle, Duration::from_millis(300)), "err Busy");

        assert_eq!(outcome(first), format!("ok {CALLBACK}"));
        home.assert_finished();
    }

    fn recovers_after_a_crash() {
        let home = Home::new();
        // The browser is spawned by the session process, so its parent is
        // the session.
        let killer = home.browser("killer-browser", "kill -9 $PPID");
        let status = home.spawn(&killer, Duration::from_secs(10)).wait().unwrap();
        assert!(!status.success(), "the session should have been killed");
        assert!(home.mimeapps_content().contains(DESKTOP_ID));
        assert!(home.desktop_file().exists());
        assert!(home.pipe_dir().exists());

        let browser = home.browser("browser", &opens_callback());
        home.assert_delivers(&browser);
        home.assert_finished();
    }
}
