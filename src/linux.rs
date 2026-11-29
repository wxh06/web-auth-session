//! Linux: make a [`pipe::CallbackPipe`] script the `x-scheme-handler/<scheme>`
//! handler for the length of one session.
//!
//! The handler is a desktop entry in `$XDG_DATA_HOME/applications` that
//! exists only while a session runs. `$XDG_CONFIG_HOME/mimeapps.list` puts it
//! first in the scheme's `[Default Applications]` list and in its
//! `[Added Associations]`, and keeps it there. Once the desktop entry is
//! gone, launchers skip the ID, as the MIME Applications specification
//! requires, and fall back to the next default: whatever the user had
//! before. Nothing has to be restored, and a killed session leaves only a
//! desktop entry that the next session for the scheme replaces and removes.
//!
//! A lock file per scheme keeps the desktop entry and the pipe directory to
//! one session at a time; a second session gets [`Error::Busy`].

mod pipe;

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use atomic_write_file::AtomicWriteFile;
use url::Url;

use crate::{Error, WebAuthSession};
use pipe::CallbackPipe;

pub(crate) fn start(session: WebAuthSession) -> Result<Url, Error> {
    let scheme = &session.callback_scheme;
    let paths = Paths::for_scheme(scheme)?;

    let _lock = lock(&paths.lock)?;
    let pipe =
        CallbackPipe::create(&paths.pipe_dir).map_err(platform("creating the callback pipe"))?;
    let _handler = Handler::install(&paths, &pipe)?;

    webbrowser::open(session.url.as_str()).map_err(platform("opening the browser"))?;
    pipe.wait(scheme, session.deadline())
}

/// Names the desktop entries, directories and lock files this crate owns.
const NAME: &str = env!("CARGO_PKG_NAME");

fn platform<E: std::fmt::Display>(context: &'static str) -> impl FnOnce(E) -> Error {
    move |error| Error::Platform(format!("{context}: {error}"))
}

struct Paths {
    /// `x-scheme-handler/<scheme>`
    key: String,
    desktop_id: String,
    desktop_file: PathBuf,
    mimeapps: PathBuf,
    lock: PathBuf,
    pipe_dir: PathBuf,
}

impl Paths {
    fn for_scheme(scheme: &str) -> Result<Self, Error> {
        let no_home = || Error::Platform("no home directory to register the handler in".to_owned());
        let desktop_id = format!("{NAME}-{scheme}.desktop");
        // Without a runtime directory, the state directory: never the
        // shared `/tmp`.
        let private = dirs::runtime_dir()
            .or_else(dirs::state_dir)
            .ok_or_else(no_home)?
            .join(NAME);
        Ok(Self {
            key: format!("x-scheme-handler/{scheme}"),
            desktop_file: dirs::data_dir()
                .ok_or_else(no_home)?
                .join("applications")
                .join(&desktop_id),
            desktop_id,
            mimeapps: dirs::config_dir()
                .ok_or_else(no_home)?
                .join("mimeapps.list"),
            lock: private.join(format!("{scheme}.lock")),
            pipe_dir: private.join(scheme),
        })
    }
}

/// The scheme's lock, held until the returned file is dropped or the process
/// exits, however it exits.
fn lock(path: &Path) -> Result<File, Error> {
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

/// The scheme's desktop entry, removed on drop.
struct Handler<'a> {
    paths: &'a Paths,
}

impl<'a> Handler<'a> {
    fn install(paths: &'a Paths, pipe: &CallbackPipe) -> Result<Self, Error> {
        let entry =
            desktop_entry(&handler_name(), &pipe.script(), &paths.key).ok_or_else(|| {
                Error::Platform("the callback pipe's path cannot go in a desktop entry".to_owned())
            })?;
        (|| {
            fs::create_dir_all(paths.desktop_file.parent().expect("has a parent"))?;
            fs::write(&paths.desktop_file, entry)
        })()
        .map_err(platform("writing the desktop entry"))?;
        let handler = Self { paths };
        prefer(&paths.mimeapps, &paths.key, &paths.desktop_id)
            .map_err(platform("updating mimeapps.list"))?;
        Ok(handler)
    }
}

impl Drop for Handler<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.paths.desktop_file);
    }
}

/// Put `ours` first in `key`'s default and added lists in the
/// `mimeapps.list` at `path`, rewriting the file only if that changes it.
fn prefer(path: &Path, key: &str, ours: &str) -> io::Result<()> {
    let before = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let after = preferred(&before, key, ours);
    if after != before {
        write_atomically(path, &after)?;
    }
    Ok(())
}

fn preferred(content: &str, key: &str, ours: &str) -> String {
    let default = list_with(get_entry(content, DEFAULTS, key).as_deref(), ours);
    let added = list_with(get_entry(content, ADDED, key).as_deref(), ours);
    set_entry(
        &set_entry(content, DEFAULTS, key, &default),
        ADDED,
        key,
        &added,
    )
}

/// Replace the file at `path` in one step, as GIO and `xdg-mime` do, so that
/// other programs reading it concurrently never see a partial file and a
/// crash never leaves one. A symbolic link is followed, so a link kept by a
/// dotfile manager stays a link.
fn write_atomically(path: &Path, content: &str) -> io::Result<()> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == ErrorKind::NotFound => path.to_owned(),
        Err(error) => return Err(error),
    };
    fs::create_dir_all(target.parent().expect("an absolute path has a parent"))?;
    let mut file = AtomicWriteFile::open(&target)?;
    file.write_all(content.as_bytes())?;
    file.commit()
}

/// The name a browser may show when asking whether to open the handler: the
/// calling program's.
fn handler_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_name()?.to_str().map(str::to_owned))
        .filter(|name| !name.chars().any(char::is_control))
        .unwrap_or_else(|| NAME.to_owned())
}

/// `None` if the script's path would need quoting in `Exec`.
///
/// The script is read by `/bin/sh` rather than executed, so it needs no
/// execute permission and works in a runtime directory mounted `noexec`.
fn desktop_entry(name: &str, script: &Path, key: &str) -> Option<String> {
    let script = script.to_str().filter(|script| {
        !script.contains(EXEC_RESERVED) && !script.chars().any(char::is_control)
    })?;
    Some(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={}\n\
         NoDisplay=true\n\
         Exec=/bin/sh {script} %u\n\
         MimeType={key};\n",
        name.replace('\\', "\\\\"),
    ))
}

/// Characters an `Exec` argument may not carry bare under the Desktop Entry
/// Specification, plus `%`, which starts a field code. Such a path is
/// refused rather than quoted: the generic `xdg-open` before xdg-utils
/// 1.3.0, used outside GNOME and KDE, splits `Exec` at whitespace and
/// ignores quotes.
const EXEC_RESERVED: &[char] = &[
    ' ', '\t', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(', ')', '`',
    '%',
];

const DEFAULTS: &str = "[Default Applications]";
/// Lists the handler among those that support the type. GIO's recommended
/// handlers, which the desktop portal offers when a sandboxed browser opens
/// the URL, come from here or from a `mimeinfo.cache` that only
/// `update-desktop-database` writes; a `[Default Applications]` entry alone
/// leaves the portal with no application to offer.
const ADDED: &str = "[Added Associations]";

fn entry_value<'l>(line: &'l str, key: &str) -> Option<&'l str> {
    let (k, v) = line.split_once('=')?;
    (k.trim() == key).then(|| v.trim())
}

fn get_entry(content: &str, section: &str, key: &str) -> Option<String> {
    let mut in_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_section = trimmed == section;
        } else if in_section && let Some(value) = entry_value(line, key) {
            return Some(value.to_owned());
        }
    }
    None
}

/// The `;`-terminated desktop ID list `list` with `id` first.
fn list_with(list: Option<&str>, id: &str) -> String {
    let rest: String = list
        .unwrap_or_default()
        .split(';')
        .filter(|item| !item.is_empty() && *item != id)
        .map(|item| format!("{item};"))
        .collect();
    format!("{id};{rest}")
}

/// `content` with `key` in `section` set to `value`. Every other line is kept
/// as it was.
fn set_entry(content: &str, section: &str, key: &str, value: &str) -> String {
    let entry = format!("{key}={value}");
    let mut lines: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut written = false;
    // Where to append within the current section: after its last
    // non-blank line, so blank lines before the next header stay put.
    let mut section_end = 0;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_section && !written {
                lines.insert(section_end, entry.clone());
                written = true;
            }
            in_section = trimmed == section;
            lines.push(line.to_owned());
            section_end = lines.len();
            continue;
        }
        if in_section && entry_value(line, key).is_some() {
            if !written {
                lines.push(entry.clone());
                written = true;
                section_end = lines.len();
            }
            continue;
        }
        lines.push(line.to_owned());
        if in_section && !trimmed.is_empty() {
            section_end = lines.len();
        }
    }
    if !written {
        if in_section {
            lines.insert(section_end, entry);
        } else {
            if lines.last().is_some_and(|last| !last.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(section.to_owned());
            lines.push(entry);
        }
    }

    let mut out = lines.join("\n");
    if !out.is_empty() && (content.is_empty() || content.ends_with('\n')) {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const KEY: &str = "x-scheme-handler/myapp";
    const OURS: &str = "web-auth-session-myapp.desktop";

    #[test]
    fn puts_ours_first_and_keeps_the_previous_default() {
        let before = "[Default Applications]\ntext/html=firefox.desktop\nx-scheme-handler/myapp = other.desktop\nimage/png=eog.desktop\n";
        let after = preferred(before, KEY, OURS);
        assert_eq!(
            after,
            "[Default Applications]\ntext/html=firefox.desktop\nx-scheme-handler/myapp=web-auth-session-myapp.desktop;other.desktop;\nimage/png=eog.desktop\n\n\
             [Added Associations]\nx-scheme-handler/myapp=web-auth-session-myapp.desktop;\n",
        );
        // So a later session leaves the file alone.
        assert_eq!(preferred(&after, KEY, OURS), after);
    }

    #[test]
    fn appends_to_the_end_of_the_section() {
        let before = "[Added Associations]\nx-scheme-handler/myapp=a.desktop;\n\n[Default Applications]\ntext/html=firefox.desktop\n\n[Removed Associations]\n";
        assert_eq!(
            set_entry(before, DEFAULTS, KEY, OURS),
            "[Added Associations]\nx-scheme-handler/myapp=a.desktop;\n\n[Default Applications]\ntext/html=firefox.desktop\nx-scheme-handler/myapp=web-auth-session-myapp.desktop\n\n[Removed Associations]\n",
        );
    }

    #[test]
    fn creates_the_section_and_file_content() {
        assert_eq!(
            set_entry("", DEFAULTS, KEY, OURS),
            "[Default Applications]\nx-scheme-handler/myapp=web-auth-session-myapp.desktop\n"
        );
        assert_eq!(
            set_entry("[Added Associations]\na=b", DEFAULTS, KEY, OURS),
            "[Added Associations]\na=b\n\n[Default Applications]\nx-scheme-handler/myapp=web-auth-session-myapp.desktop",
        );
        assert_eq!(
            get_entry("[Other]\nx-scheme-handler/myapp=x\n", DEFAULTS, KEY),
            None
        );
    }

    #[test]
    fn edits_desktop_id_lists() {
        assert_eq!(list_with(None, OURS), "web-auth-session-myapp.desktop;");
        assert_eq!(
            list_with(
                Some("a.desktop;web-auth-session-myapp.desktop;b.desktop"),
                OURS
            ),
            "web-auth-session-myapp.desktop;a.desktop;b.desktop;",
        );
    }

    #[test]
    fn writes_atomically_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles/mimeapps.list");
        fs::create_dir(target.parent().unwrap()).unwrap();
        fs::write(&target, "old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("mimeapps.list");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_atomically(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);

        let fresh = dir.path().join("config/mimeapps.list");
        write_atomically(&fresh, "x").unwrap();
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "x");
    }

    #[test]
    fn writes_a_desktop_entry() {
        let entry = |script: &str| desktop_entry("tool", Path::new(script), KEY);
        assert_eq!(
            entry("/run/user/1000/web-auth-session/myapp/deliver").unwrap(),
            "[Desktop Entry]\nType=Application\nName=tool\nNoDisplay=true\n\
             Exec=/bin/sh /run/user/1000/web-auth-session/myapp/deliver %u\n\
             MimeType=x-scheme-handler/myapp;\n",
        );
        assert_eq!(entry("/home/a b/deliver"), None);
        assert_eq!(entry("/home/50%/deliver"), None);
        assert_eq!(entry("/home/a\nb/deliver"), None);
    }
}
