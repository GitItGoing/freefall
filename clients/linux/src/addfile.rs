//! `freefall-linux add "..."`: the user adds to the task while it runs, from
//! another terminal, over ssh or from a key bound to a script.
//!
//! Like the stop file it needs nothing from the desktop. While a run is
//! going it has the folder `~/.freefall/add` (0700), looked at every 100 ms.
//! Each message is a file of its own there (0600), written under another name
//! first, so the run never reads half of one, and named after the time, so
//! they arrive in order. The run renames a file as it takes it; that is how
//! the command knows. Messages from before the run are never read.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::stopfile::{self, private_dir};

/// The folder's name under the Freefall data folder (`~/.freefall`).
pub const DIR: &str = "add";
const READY: &str = "txt";
const PARTIAL: &str = "tmp";
const TAKEN: &str = "got";

/// What the brain takes at most in one message (`MAX_ADD_CHARS`).
pub const MAX_CHARS: usize = 4000;
const MAX_BYTES: u64 = 4 * MAX_CHARS as u64;

/// How long the command waits for the run to take the message: it may be in
/// the middle of typing a long text.
pub const TAKEN_WITHIN: Duration = Duration::from_secs(10);

/// `~/.freefall/add`, next to the stop file. None without a home folder.
pub fn default_path() -> Option<PathBuf> {
    Some(stopfile::default_path()?.with_file_name(DIR))
}

/// Whether `dir` is a folder itself, not a link to one.
fn is_folder(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir())
}

/// Hand `text` to the running client. Err: why it did not get there, in one
/// line; nothing is left behind then.
pub fn send(dir: &Path, text: &str, within: Duration) -> Result<(), String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Err("the message is empty".into());
    }
    let length = text.chars().count();
    if length > MAX_CHARS {
        return Err(format!(
            "the message is too long ({length} characters, at most {MAX_CHARS})"
        ));
    }
    if !is_folder(dir) {
        return Err("no Freefall is running".into());
    }
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_nanos());
    let partial = dir.join(format!("{at:030}-{}.{PARTIAL}", std::process::id()));
    let ready = partial.with_extension(READY);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&partial)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&partial, &ready));
    if let Err(err) = written {
        let _ = std::fs::remove_file(&partial);
        return Err(format!("{}: {err}", dir.display()));
    }
    let start = Instant::now();
    while start.elapsed() < within && ready.exists() {
        std::thread::sleep(stopfile::POLL / 2);
    }
    let say = |err: std::io::Error| format!("{}: {err}", dir.display());
    // Still there: taken back, unless the run is quicker.
    if gone(std::fs::remove_file(&ready)).map_err(say)? {
        Err("no running Freefall took it".into())
    } else if gone(std::fs::remove_file(ready.with_extension(TAKEN))).map_err(say)? {
        Ok(())
    } else {
        Err("Freefall ended before it read it".into())
    }
}

/// The running client's side. The folder is there from the first look to the
/// end: a launch that is refused before its task starts must not touch the
/// messages of the run that goes on.
pub struct Inbox {
    dir: PathBuf,
    open: bool,
    looked: Option<Instant>,
    /// Reading the folder failed; said once.
    broken: bool,
}

impl Inbox {
    pub fn new(dir: PathBuf) -> Self {
        Inbox {
            dir,
            open: false,
            looked: None,
            broken: false,
        }
    }

    /// Make the folder, without the messages of an earlier run.
    fn begin(&mut self) -> std::io::Result<()> {
        let none = || std::io::Error::other("the folder for messages has no parent");
        private_dir(self.dir.parent().ok_or_else(none)?)?;
        if std::fs::symlink_metadata(&self.dir).is_ok() && !is_folder(&self.dir) {
            return Err(std::io::Error::other("it is there and is not a folder"));
        }
        private_dir(&self.dir)?;
        self.open = true;
        clear(&self.dir)
    }

    /// The oldest message that waits. Looks at most once per `stopfile::POLL`.
    pub fn take(&mut self) -> Option<String> {
        if self.broken || self.looked.is_some_and(|t| t.elapsed() < stopfile::POLL) {
            return None;
        }
        self.looked = Some(Instant::now());
        let begun = if self.open { Ok(()) } else { self.begin() };
        match begun.and_then(|()| oldest(&self.dir)) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("note: nothing can be added to this task: {}: {err}", self.dir.display());
                self.broken = true;
                None
            }
        }
    }
}

impl Drop for Inbox {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        // Without the folder the command says at once that nothing runs.
        if let Err(err) = clear(&self.dir).and_then(|()| std::fs::remove_dir(&self.dir)) {
            eprintln!("note: {} is left behind: {err}", self.dir.display());
        }
    }
}

/// Remove the messages in `dir`; nothing else is ever in it.
fn clear(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|e| [READY, PARTIAL, TAKEN].iter().any(|k| e == *k))
        {
            gone(std::fs::remove_file(path))?;
        }
    }
    Ok(())
}

/// Whether this removed (or renamed) the file; false: someone else did.
fn gone(removed: std::io::Result<()>) -> std::io::Result<bool> {
    match removed {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn oldest(dir: &Path) -> std::io::Result<Option<String>> {
    let mut ready = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == READY) {
            ready.push(path);
        }
    }
    ready.sort();
    for path in ready {
        let text = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() && m.len() <= MAX_BYTES => std::fs::read_to_string(&path),
            Ok(_) => Err(std::io::Error::other("not a message of this command")),
            Err(err) => Err(err),
        };
        match text {
            Ok(text) if !text.trim().is_empty() => {
                // The command takes a message back that nobody took in time.
                if gone(std::fs::rename(&path, path.with_extension(TAKEN)))? {
                    return Ok(Some(text));
                }
            }
            Ok(_) => {
                gone(std::fs::remove_file(&path))?;
            }
            Err(err) => {
                eprintln!("note: a message was not added: {}: {err}", path.display());
                gone(std::fs::remove_file(&path))?;
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_millis(150);

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("freefall-add-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join(".freefall").join(DIR)
    }

    fn done(d: &Path) {
        let _ = std::fs::remove_dir_all(d.parent().unwrap().parent().unwrap());
    }

    /// The inbox of a run that began to look.
    fn opened(d: &Path) -> Inbox {
        let mut inbox = Inbox::new(d.to_path_buf());
        assert_eq!(inbox.take(), None);
        assert!(inbox.open && !inbox.broken);
        inbox
    }

    /// The next message within 5 s.
    fn next(inbox: &mut Inbox) -> Option<String> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if let Some(text) = inbox.take() {
                return Some(text);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn messages_arrive_whole_once_and_in_order() {
        let d = dir("order");
        let mut inbox = opened(&d);
        let to = d.clone();
        let sender = std::thread::spawn(move || {
            send(&to, "  only with\n a washer ", TAKEN_WITHIN).unwrap();
            send(&to, "née Élan 🏠", TAKEN_WITHIN).unwrap();
        });
        assert_eq!(next(&mut inbox).as_deref(), Some("only with a washer"));
        assert_eq!(next(&mut inbox).as_deref(), Some("née Élan 🏠"));
        sender.join().unwrap();
        std::thread::sleep(stopfile::POLL);
        assert_eq!(inbox.take(), None, "each one once");
        // Several wait at the same time: the oldest first.
        for (name, text) in [("2", "second"), ("1", "first"), ("3", "third")] {
            std::fs::write(d.join(format!("{name}.{READY}")), text).unwrap();
        }
        let all: Vec<_> = (0..3).map(|_| next(&mut inbox).unwrap()).collect();
        assert_eq!(all, ["first", "second", "third"]);
        drop(inbox);
        done(&d);
    }

    #[test]
    fn without_a_run_the_command_says_so_and_leaves_nothing() {
        let d = dir("nobody");
        assert_eq!(send(&d, "hi", SOON).unwrap_err(), "no Freefall is running");
        assert!(!d.exists());
        // A run that ended takes its folder along.
        drop(opened(&d));
        assert_eq!(send(&d, "hi", SOON).unwrap_err(), "no Freefall is running");
        // One that was killed can not: the message is taken back.
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(send(&d, "hi", SOON).unwrap_err(), "no running Freefall took it");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        done(&d);
    }

    #[test]
    fn a_message_the_run_ended_without_reading_is_not_called_taken() {
        let d = dir("unread");
        let inbox = opened(&d);
        let to = d.clone();
        let sender = std::thread::spawn(move || send(&to, "hi", TAKEN_WITHIN));
        let start = Instant::now();
        while std::fs::read_dir(&d).unwrap().count() == 0 {
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        std::thread::sleep(stopfile::POLL);
        drop(inbox);
        assert_eq!(sender.join().unwrap().unwrap_err(), "Freefall ended before it read it");
        done(&d);
    }

    #[test]
    fn a_second_launch_that_never_ran_leaves_the_first_ones_messages_alone() {
        let d = dir("second");
        let mut first = opened(&d);
        std::fs::write(d.join("1.txt"), "hi").unwrap();
        // Refused by the brain before the session looked for messages.
        drop(Inbox::new(d.clone()));
        assert_eq!(next(&mut first).as_deref(), Some("hi"));
        drop(first);
        done(&d);
    }

    #[test]
    fn what_an_earlier_run_left_is_never_read() {
        let d = dir("stale");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("1.txt"), "buy it").unwrap();
        std::fs::write(d.join("2.tmp"), "half a mess").unwrap();
        let inbox = opened(&d);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        drop(inbox);
        assert!(!d.exists());
        done(&d);
    }

    #[test]
    fn empty_and_too_long_messages_are_refused_before_anything_is_written() {
        let d = dir("limits");
        let _inbox = opened(&d);
        for empty in ["", " \n\t "] {
            assert!(send(&d, empty, SOON).unwrap_err().contains("empty"));
        }
        let most = "é".repeat(MAX_CHARS);
        assert!(send(&d, &format!("{most}x"), SOON).unwrap_err().contains("too long"));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        // The longest one, of the widest characters, still goes through.
        std::fs::write(d.join("1.txt"), "🏠".repeat(MAX_CHARS)).unwrap();
        assert_eq!(oldest(&d).unwrap().unwrap().chars().count(), MAX_CHARS);
        done(&d);
    }

    #[test]
    fn a_half_written_a_broken_and_a_huge_file_are_not_messages() {
        let d = dir("broken");
        let _inbox = opened(&d);
        std::fs::write(d.join("0.tmp"), "half").unwrap();
        std::fs::write(d.join("1.txt"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(d.join("2.txt"), "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        std::fs::write(d.join("3.txt"), "").unwrap();
        std::fs::write(d.join("4.txt"), "good").unwrap();
        assert_eq!(oldest(&d).unwrap().as_deref(), Some("good"));
        assert_eq!(oldest(&d).unwrap(), None);
        assert!(d.join("0.tmp").exists(), "still being written");
        done(&d);
    }

    #[test]
    fn a_folder_that_goes_away_ends_the_messages_not_the_run() {
        let d = dir("gone");
        let mut inbox = opened(&d);
        std::fs::remove_dir_all(&d).unwrap();
        std::thread::sleep(stopfile::POLL);
        assert_eq!(inbox.take(), None);
        assert!(inbox.broken);
        done(&d);
    }

    #[cfg(unix)]
    #[test]
    fn files_and_folder_are_private_and_links_are_never_followed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let d = dir("private");
        let top = d.parent().unwrap().to_path_buf();
        // Another folder behind a link: refused on both sides.
        let other = top.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::create_dir_all(&top).unwrap();
        std::fs::write(other.join("mine.txt"), "keep me").unwrap();
        symlink(&other, &d).unwrap();
        let mut refused = Inbox::new(d.clone());
        assert_eq!(refused.take(), None);
        assert!(refused.broken);
        drop(refused);
        assert!(send(&d, "hi", SOON).is_err());
        assert!(other.join("mine.txt").exists());
        std::fs::remove_file(&d).unwrap();

        let inbox = opened(&d);
        assert_eq!((mode(&top), mode(&d)), (0o700, 0o700));
        // A link among the messages is removed unread, its target stays.
        symlink(other.join("mine.txt"), d.join("1.txt")).unwrap();
        assert_eq!(oldest(&d).unwrap(), None);
        assert!(!d.join("1.txt").exists() && other.join("mine.txt").exists());
        let to = d.clone();
        let sender = std::thread::spawn(move || send(&to, "hi", TAKEN_WITHIN));
        let start = Instant::now();
        let file = loop {
            let found = std::fs::read_dir(&d).unwrap().find_map(|e| {
                let p = e.unwrap().path();
                (p.extension()? == READY).then_some(p)
            });
            if let Some(p) = found {
                break p;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
        };
        assert_eq!(mode(&file), 0o600);
        assert_eq!(oldest(&d).unwrap().as_deref(), Some("hi"));
        sender.join().unwrap().unwrap();
        drop(inbox);
        done(&d);
    }
}
