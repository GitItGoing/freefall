//! `open "..."` in drive mode: start an app or a web site with no keyboard or
//! pointer, so it does not matter which window has the focus. After
//! sergiomeyer23's public #1396.
//!
//! Only what the user could pick in the desktop's own menu (its .desktop
//! entries), the usual folders of the home folder, and bare `http(s)://host`
//! addresses: no path or query, so nothing can be smuggled out in one. No
//! shell is involved.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::backend::Opened;

#[derive(Debug, PartialEq)]
pub enum Target {
    Site(String),
    Folder(PathBuf, String),
    /// The .desktop file and the name to report.
    App(PathBuf, String),
}

const NOT_FOUND: &str = "open_not_found";
const FOLDERS: [&str; 6] = ["Desktop", "Documents", "Downloads", "Music", "Pictures", "Videos"];
/// How long a starter gets to fail before it counts as started: `gio launch`
/// returns at once, `xdg-open` can live as long as the browser.
const START_WAIT: Duration = Duration::from_millis(1500);

fn bare_site(url: &str) -> Option<&str> {
    let host = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host = host.strip_suffix('/').unwrap_or(host);
    let ok = host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && part.len() <= 63
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    ok.then_some(url)
}

/// The desktop's menu folders, the user's first. XDG_DATA_DIRS is where Snap
/// and Flatpak add theirs.
fn app_dirs(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    let home = set("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| set("HOME").map(|h| Path::new(&h).join(".local/share")));
    let system = set("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(std::env::split_paths(&system))
        .filter(|d| d.is_absolute())
        .map(|d| d.join("applications"))
        .collect()
}

/// The names one menu entry answers to, the shown one first. None for an
/// entry the menu does not show or that needs a terminal.
fn entry_names(id: &str, file: &str) -> Option<Vec<String>> {
    let mut shown = None;
    let mut others = vec![id.to_string()];
    others.extend(id.rsplit('.').next().map(String::from));
    let mut inside = false;
    for line in file.lines() {
        if line.starts_with('[') {
            inside = line.trim() == "[Desktop Entry]";
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| inside) else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "NoDisplay" | "Hidden" | "Terminal" if value == "true" => return None,
            "Type" if value != "Application" => return None,
            "Name" => shown = Some(value.to_string()),
            // The model reads the screen in the user's language.
            k if k.starts_with("Name[") || k == "GenericName" => others.push(value.to_string()),
            _ => {}
        }
    }
    let mut names = vec![shown?];
    names.extend(others);
    Some(names)
}

pub fn resolve(name: &str, dirs: &[PathBuf], home: Option<&Path>) -> Result<Target, String> {
    let name = name.trim();
    if name.contains("://") {
        return bare_site(name)
            .map(|u| Target::Site(u.to_string()))
            .ok_or_else(|| "bad_command: open takes only a site address like https://example.com".into());
    }
    let wanted = name.to_lowercase();
    // The best match wins over the first one: an app called Files over one
    // whose generic name is that. Lower is better, then the user's folder,
    // then the file name, so the same name always opens the same app.
    let mut best: Option<(bool, Target)> = None;
    let mut seen = HashSet::new();
    for dir in dirs {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        for path in files {
            let Some(id) = path
                .file_name()
                .and_then(|f| f.to_str())
                .and_then(|f| f.strip_suffix(".desktop"))
                .map(String::from)
            else {
                continue;
            };
            // An entry in an earlier folder replaces the later ones, also
            // when it only hides the app.
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(names) = std::fs::read_to_string(&path).ok().and_then(|f| entry_names(&id, &f)) else {
                continue;
            };
            let exact = names[0].to_lowercase() == wanted;
            if (exact || names.iter().any(|n| n.to_lowercase() == wanted))
                && best.as_ref().is_none_or(|(b, _)| exact && !b)
            {
                best = Some((exact, Target::App(path, names[0].clone())));
            }
        }
    }
    if let Some((_, app)) = best {
        return Ok(app);
    }
    if let (Some(home), Some(folder)) = (home, FOLDERS.iter().find(|f| f.to_lowercase() == wanted)) {
        let path = home.join(folder);
        if path.is_dir() {
            return Ok(Target::Folder(path, folder.to_string()));
        }
    }
    Err(NOT_FOUND.into())
}

/// Whether an environment variable must not reach a started app: the token
/// that allows drive, and any model key.
fn private_var(name: &str) -> bool {
    name.starts_with("FREEFALL_") || name.ends_with("_API_KEY")
}

/// Start `cmd` without them.
pub fn keep_secrets(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(private_var) {
            cmd.env_remove(key);
        }
    }
}

/// Start `program`; Ok(None) while it still runs after [`START_WAIT`].
fn start(program: &str, args: &[&std::ffi::OsStr]) -> std::io::Result<Option<ExitStatus>> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    keep_secrets(&mut cmd);
    #[cfg(unix)]
    {
        // Ctrl+C in Freefall's terminal must not end the user's app.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + START_WAIT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::spawn(move || child.wait());
    Ok(None)
}

/// What the windows of a menu entry's app may call themselves (WM_CLASS): the
/// name the entry gives for that, its own name, and its program.
fn window_classes(id: &str, file: &str) -> Vec<String> {
    let main = file.split("\n[").next().unwrap_or(file);
    let value = |key: &str| {
        main.lines()
            .find_map(|l| l.split_once('=').filter(|(k, _)| k.trim() == key))
            .map(|(_, v)| v.trim())
    };
    let program = value("Exec")
        .and_then(|e| e.split_whitespace().next())
        .and_then(|p| p.trim_matches('"').rsplit('/').next())
        // These start many different apps.
        .filter(|p| !["env", "sh", "bash", "flatpak", "snap", "java"].contains(p) && !p.starts_with("python"));
    let mut out: Vec<String> = [value("StartupWMClass"), Some(id), program]
        .into_iter()
        .flatten()
        .map(str::to_lowercase)
        .filter(|c| !c.is_empty())
        .collect();
    out.dedup();
    out
}

/// Open `name` and say what was opened. An app that runs already is brought
/// to the front instead, where `bring_forward` can: it gets the names its
/// windows may have and says whether one of them is in front now.
pub fn open(name: &str, bring_forward: &mut dyn FnMut(&[String]) -> bool) -> Result<Opened, String> {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    let dirs = app_dirs(&|k| std::env::var_os(k));
    let (kind, shown, tries): (_, _, Vec<(&str, Vec<std::ffi::OsString>)>) =
        match resolve(name, &dirs, home.as_deref())? {
            Target::Site(url) => ("url", url.clone(), vec![("xdg-open", vec![url.into()])]),
            Target::Folder(path, shown) => ("folder", shown, vec![("xdg-open", vec![path.into()])]),
            Target::App(path, shown) => {
                let id = path.file_stem().unwrap_or_default().to_os_string();
                let entry = std::fs::read_to_string(&path).unwrap_or_default();
                if bring_forward(&window_classes(&id.to_string_lossy(), &entry)) {
                    return Ok(Opened {
                        kind: "app",
                        name: shown,
                    });
                }
                // gio is part of GLib; KDE without it has gtk-launch or neither.
                let gio = vec!["launch".into(), path.into_os_string()];
                ("app", shown, vec![("gio", gio), ("gtk-launch", vec![id])])
            }
        };
    let mut why = String::new();
    for (program, args) in tries {
        let args: Vec<&std::ffi::OsStr> = args.iter().map(|a| a.as_os_str()).collect();
        match start(program, &args) {
            Ok(None) => return Ok(Opened { kind, name: shown }),
            Ok(Some(status)) if status.success() => return Ok(Opened { kind, name: shown }),
            Ok(Some(status)) => why = format!("{program}: {status}"),
            Err(e) => why = format!("{program}: {e}"),
        }
    }
    Err(format!("bad_command: could not open it ({why})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_bare_sites() {
        let site = |u: &str| resolve(u, &[], None);
        assert_eq!(
            site("https://youtube.com"),
            Ok(Target::Site("https://youtube.com".into()))
        );
        assert!(site(" https://www.google.com/ ").is_ok());
        for bad in [
            "https://x.com/a",
            "https://x.com?d=1",
            "https://x.com#d",
            "https://u@example.com",
            "https://x.com:22",
            "https://localhost",
            "https://a..com",
            "https://.com",
            "https://-x.com",
            "https://",
            "file:///etc/passwd",
            "ssh://host.com",
        ] {
            assert!(site(bad).unwrap_err().starts_with("bad_command"), "{bad}");
        }
        assert_eq!(site("mailto:a@example.com"), Err(NOT_FOUND.into()));
    }

    fn write(dir: &Path, id: &str, text: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(format!("{id}.desktop")),
            format!("[Desktop Entry]\nType=Application\n{text}"),
        )
        .unwrap();
    }

    #[test]
    fn apps_and_folders_the_user_could_pick() {
        let root = std::env::temp_dir().join(format!("freefall-launcher-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (mine, system) = (root.join("mine"), root.join("system"));
        write(
            &system,
            "org.gnome.Calculator",
            "Name=Calculator\nName[pt_BR]=Calculadora\nExec=x\n[Desktop Action new]\nName=New Window\n",
        );
        write(&system, "aaa", "Name=Tool\nGenericName=Files\n");
        write(&system, "org.gnome.Nautilus", "Name=Files\n");
        write(&system, "hidden", "Name=Hidden\nNoDisplay=true\n");
        write(&system, "htop", "Name=Htop\nTerminal=true\n");
        write(&system, "removed", "Name=Removed\n");
        write(&mine, "removed", "Name=Removed\nHidden=true\n");
        write(&system, "nameless", "Exec=x\n");
        fs::write(system.join("broken.desktop"), [0xff, 0xfe, 0x00]).unwrap();
        fs::create_dir_all(root.join("Downloads")).unwrap();
        let dirs = [mine, system.clone(), root.join("missing")];
        let find = |n: &str| resolve(n, &dirs, Some(&root));
        let calc = Target::App(system.join("org.gnome.Calculator.desktop"), "Calculator".into());
        for name in ["Calculator", "calculadora", "org.gnome.calculator", " calculator "] {
            assert_eq!(find(name).as_ref(), Ok(&calc), "{name}");
        }
        assert_eq!(
            find("files"),
            Ok(Target::App(system.join("org.gnome.Nautilus.desktop"), "Files".into())),
            "its name beats another app's generic name"
        );
        assert_eq!(
            find("downloads"),
            Ok(Target::Folder(root.join("Downloads"), "Downloads".into()))
        );
        for name in [
            "hidden",
            "htop",
            "removed",
            "nameless",
            "broken",
            "New Window",
            "nothing",
            "Music",
            "",
            "/bin/sh",
            "../../etc",
            "calculator --help",
        ] {
            assert_eq!(find(name), Err(NOT_FOUND.into()), "{name}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_running_app_is_known_by_the_names_its_windows_use() {
        let of = |file: &str| window_classes("org.gnome.Calculator", &format!("[Desktop Entry]\n{file}"));
        assert_eq!(
            of("Exec=/usr/bin/gnome-calculator %U\n"),
            ["org.gnome.calculator", "gnome-calculator"]
        );
        assert_eq!(
            of("StartupWMClass=Calc\nExec=calc\n[Desktop Action a]\nExec=other\n"),
            ["calc", "org.gnome.calculator", "calc"]
        );
        // A program that starts any app names none, and neither does an action.
        for exec in [
            "env A=1 x",
            "/usr/bin/flatpak run x",
            "python3 x.py",
            "\"/bin/sh\" -c x",
            "",
        ] {
            assert_eq!(of(&format!("Exec={exec}\n")), ["org.gnome.calculator"], "{exec}");
        }
        assert_eq!(of("Name=x\n[Desktop Action a]\nExec=other\n"), ["org.gnome.calculator"]);
    }

    #[test]
    fn menu_folders_come_from_the_desktop_and_keys_stay_here() {
        let dirs =
            |vars: &'static [(&str, &str)]| app_dirs(&|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.into()));
        assert_eq!(
            dirs(&[("HOME", "/h")]),
            [
                "/h/.local/share/applications",
                "/usr/local/share/applications",
                "/usr/share/applications"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            dirs(&[("XDG_DATA_HOME", "/d"), ("XDG_DATA_DIRS", "/snap::rel"), ("HOME", "/h")]),
            ["/d/applications", "/snap/applications"].map(PathBuf::from),
            "a relative or empty entry is not looked in"
        );
        for key in ["FREEFALL_OWNER_TOKEN", "OPENAI_API_KEY"] {
            assert!(private_var(key));
        }
        assert!(!private_var("PATH") && !private_var("DISPLAY"));
    }

    #[cfg(unix)]
    #[test]
    fn a_starter_that_fails_is_told_apart_from_one_that_stays() {
        assert!(start("false", &[]).unwrap().is_some_and(|s| !s.success()));
        assert!(start("true", &[]).unwrap().is_some_and(|s| s.success()));
        assert!(
            start("sleep", &["3".as_ref()]).unwrap().is_none(),
            "still running: started"
        );
        assert!(start("/nonexistent/x", &[]).is_err());
    }
}
