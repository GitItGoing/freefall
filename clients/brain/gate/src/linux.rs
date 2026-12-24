//! `linux_deny` of `freefall/safety/gate.py`: shell text typed on a Linux
//! client that gains root, powers off, ends the session or wipes disks,
//! matched only in command position. Command names are matched as typed:
//! Linux has no `Reboot` command, so "Reboot the router" is prose.

use std::sync::LazyLock;

use freefall_pycompat::re::PyRe;
use freefall_pycompat::text::split;

use crate::rules::LINE_BREAKS;

const HARD: &[&str] = &[
    "pkexec",
    "doas",
    "run0",
    "wipefs",
    "fdisk",
    "sfdisk",
    "mkswap",
    "blkdiscard",
];
/// English words too: denied alone or with an argument the command takes.
const WORDS: &[&str] = &["shutdown", "reboot", "poweroff", "halt", "parted", "shred"];
/// systemctl and loginctl options that take the next token as their value.
const CTL_VALUE_OPTIONS: &[&str] = &[
    "-H",
    "--host",
    "-M",
    "--machine",
    "-t",
    "--type",
    "-p",
    "--property",
    "-P",
    "-s",
    "--signal",
    "-n",
    "--lines",
    "-o",
    "--output",
    "--root",
    "--image",
    "--message",
    "--when",
    "--kill-whom",
    "--job-mode",
    "--state",
    "--what",
];
const SYSTEMCTL_VERBS: &[&str] = &[
    "poweroff",
    "reboot",
    "soft-reboot",
    "halt",
    "kexec",
    "isolate",
    "rescue",
    "emergency",
    "suspend",
    "hibernate",
    "hybrid-sleep",
    "suspend-then-hibernate",
];
const LOGINCTL_VERBS: &[&str] = &[
    "poweroff",
    "reboot",
    "halt",
    "kexec",
    "suspend",
    "hibernate",
    "terminate-session",
    "terminate-user",
    "terminate-seat",
    "kill-session",
    "kill-user",
];
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "fish", "ash"];

static ASSIGNMENT: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"[A-Za-z_][A-Za-z0-9_]*="));
/// A redirection may come before the command: `2>/dev/null reboot`.
static REDIRECTION: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"[0-9]*[<>]+[&|]?"));
static QUOTED_ASSIGNMENT: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r#"[A-Za-z_][A-Za-z0-9_]*=(["'])"#));
static WORD_ARGUMENT: LazyLock<PyRe> =
    LazyLock::new(|| PyRe::plain(r"now$|[-+/~.$<>]|[0-9]+(?:$|[:<>])|.*[/.][A-Za-z0-9_]"));
static POWER_TARGET: LazyLock<PyRe> =
    LazyLock::new(|| PyRe::plain(r"(?:poweroff|reboot|halt|kexec|rescue|emergency|suspend|hibernate)\.target"));
static DISK_WRITE: LazyLock<PyRe> =
    LazyLock::new(|| PyRe::plain(r">\|?[ \t]*/dev/(?:sd|hd|vd|xvd|nvme|mmcblk|dm-|mapper/|disk/)"));
static SHELL_COMMAND: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"-[A-Za-z]*c"));
static RECURSIVE: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"-[a-zA-Z]*R[a-zA-Z]*|--recursive"));
static ROOT_FOLDER: LazyLock<PyRe> = LazyLock::new(|| PyRe::plain(r"/[/*.]*"));

/// A word that runs the next word as a command: its options that take the
/// next token as their value. None for any other word.
fn wrapper(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "env" => Some(&["-u", "--unset", "-C", "--chdir"]),
        "exec" => Some(&["-a"]),
        "time" => Some(&["-o", "--output", "-f", "--format"]),
        "nice" => Some(&["-n", "--adjustment"]),
        "nohup" | "eval" | "command" | "setsid" | "busybox" => Some(&[]),
        "then" | "do" | "else" | "if" | "elif" | "while" | "until" => Some(&[]),
        "timeout" => Some(&["-k", "--kill-after", "-s", "--signal"]),
        "xargs" => Some(&[
            "-a",
            "--arg-file",
            "-d",
            "--delimiter",
            "-E",
            "-I",
            "-L",
            "--max-lines",
            "-n",
            "--max-args",
            "-P",
            "--max-procs",
            "-s",
            "--max-chars",
        ]),
        _ => None,
    }
}

/// `_linux_command_denied`: whether the command `name` (wrappers already
/// skipped) with `args` is denied.
fn command_denied(name: &str, args: &[&str]) -> bool {
    let first = args.first().copied();
    match name {
        _ if HARD.contains(&name) => true,
        // `reboot x` passes x to the firmware and reboots.
        _ if WORDS.contains(&name) => {
            first.is_none_or(|a| WORD_ARGUMENT.match_(a).is_some()) || (name == "reboot" && args.len() == 1)
        }
        "su" => first.is_none_or(|a| a.starts_with('-') || a == "root"),
        "systemctl" | "loginctl" => {
            let mut i = 0;
            while i < args.len() && args[i].starts_with('-') {
                i += if CTL_VALUE_OPTIONS.contains(&args[i]) { 2 } else { 1 };
            }
            let verb = args.get(i).copied().unwrap_or_default();
            let verbs = if name == "systemctl" {
                SYSTEMCTL_VERBS
            } else {
                LOGINCTL_VERBS
            };
            verbs.contains(&verb)
                || (matches!(verb, "start" | "restart") && args[i + 1..].iter().any(|a| POWER_TARGET.is_full(a)))
        }
        "init" | "telinit" => matches!(first, Some("0" | "6")),
        // Process -1 is every process of the user.
        "kill" | "killall" => args.iter().skip(1).any(|a| *a == "-1"),
        "chmod" | "chown" => args.iter().any(|a| RECURSIVE.is_full(a)) && args.iter().any(|a| ROOT_FOLDER.is_full(a)),
        _ => false,
    }
}

/// `_linux_segment_denied`: whether one shell command, split into words, is
/// denied. Each step moves forward, so any nesting is read once.
fn segment_denied(tokens: &[&str]) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if ASSIGNMENT.match_(tokens[i]).is_some() {
            i += 1;
            continue;
        }
        if let Some(redirection) = REDIRECTION.match_(tokens[i]) {
            // `>file` is one word, `> file` two.
            i += if redirection[0].len() == tokens[i].len() { 2 } else { 1 };
            continue;
        }
        let name = tokens[i].rsplit('/').next().unwrap_or_default();
        i += 1;
        if let Some(value_options) = wrapper(name) {
            if name == "command" && matches!(tokens.get(i), Some(&("-v" | "-V"))) {
                return false; // only says what the word would run
            }
            while i < tokens.len() && tokens[i].starts_with('-') {
                i += if value_options.contains(&tokens[i]) { 2 } else { 1 };
            }
            if name == "timeout" {
                i += 1; // the time comes before the command
            }
        } else if SHELLS.contains(&name) {
            // `sh -c reboot` runs its argument as a command line.
            while i < tokens.len() && SHELL_COMMAND.match_(tokens[i]).is_none() {
                i += 1;
            }
            i += 1;
        } else {
            return command_denied(name, tokens.get(i..).unwrap_or_default());
        }
    }
    false
}

/// `_linux_tokens`: one shell command as words, without the quotes around
/// them and up to a comment. A quoted assignment with spaces
/// (`A="b c" reboot`) is one word.
fn tokens(segment: &str) -> Vec<&str> {
    let words = split(segment);
    let mut out = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        i += 1;
        if word.starts_with('#') {
            break;
        }
        if let Some(quoted) = QUOTED_ASSIGNMENT.match_(word)
            && !word[quoted[0].len()..].contains(&quoted[1])
        {
            // Never closed: read on as separate words.
            if let Some(close) = words[i..].iter().position(|w| w.contains(&quoted[1])) {
                i += close + 1;
            }
        }
        out.push(word.trim_matches(['"', '\'']));
    }
    out
}

/// `linux_deny(text)`: whether shell `text` (`normalize_for_deny`) runs a
/// denied command on Linux.
pub fn linux_deny(text: &str) -> bool {
    // `&` and `|` are part of a redirection right after `>` or `<`.
    let mut before = ' ';
    let separator = |c: char| {
        let redirects = matches!(before, '<' | '>') && matches!(c, '&' | '|');
        before = c;
        !redirects && (";&|(){}!`".contains(c) || LINE_BREAKS.contains(&c))
    };
    DISK_WRITE.is_search(text) || text.split(separator).any(|segment| segment_denied(&tokens(segment)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_commands_and_leaves_prose() {
        for yes in [
            "reboot",
            "ls; shutdown -h now",
            "env -u HOME su -",
            "systemctl --force reboot",
            "bash -o pipefail -c reboot",
            "cat x >| /dev/nvme0n1",
            "timeout 5 reboot",
            "2>/dev/null reboot",
            ">&2 reboot",
            ">| out reboot",
            "echo ok >&2 & reboot",
            "FOO=\"a b\" reboot",
        ] {
            assert!(linux_deny(yes), "{yes}");
        }
        for no in [
            "systemctl -H",
            "",
            "sh",
            "Reboot",
            "su casa",
            "halt all work",
            "kill -1 4242",
            "env A=1",
            "timeout",
            "timeout 5",
            ">",
            "echo >&2 reboot",
            "FOO=\"a reboot b\" echo ok",
        ] {
            assert!(!linux_deny(no), "{no}");
        }
    }

    #[test]
    fn a_long_chain_is_read_once() {
        let start = std::time::Instant::now();
        assert!(linux_deny(&("sh -c ".repeat(20_000) + "reboot")));
        assert!(!linux_deny(&("env A=1 nice -n 1 ".repeat(20_000) + "echo ok")));
        assert!(start.elapsed().as_secs() < 5);
    }
}
