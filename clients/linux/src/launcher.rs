//! `open "..."` in drive mode: start an app, or open a folder, a file or a link
//! with no keyboard or pointer, so it does not matter which window has the
//! focus. After sergiomeyer23's public #1396.
//!
//! Apps are what the desktop's own menu lists (its .desktop entries), folders
//! the usual ones of the home folder by name. A path (`/...`, `~/...`) and a
//! link of any scheme go to the desktop's opener as one argument. No shell is
//! involved, and neither can start with "-", so none is read as an option.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use freefall_client_core::backend::Opened;

#[derive(Debug, PartialEq)]
pub enum Target {
    /// Any `scheme:...`.
    Link(String),
    File(PathBuf, String),
    Folder(PathBuf, String),
    /// The .desktop file and the name to report.
    App(PathBuf, String),
}

const NOT_FOUND: &str = "open_not_found";
/// The usual folders, and what user-dirs.dirs calls them: their real names are
/// in the user's language.
const FOLDERS: [(&str, &str); 6] = [
    ("Desktop", "XDG_DESKTOP_DIR"),
    ("Documents", "XDG_DOCUMENTS_DIR"),
    ("Downloads", "XDG_DOWNLOAD_DIR"),
    ("Music", "XDG_MUSIC_DIR"),
    ("Pictures", "XDG_PICTURES_DIR"),
    ("Videos", "XDG_VIDEOS_DIR"),
];
/// How long a starter gets to fail before it counts as started: `gio launch`
/// returns at once, `xdg-open` can live as long as the browser.
const START_WAIT: Duration = Duration::from_millis(1500);

/// `scheme:...`, and not a name with a colon in it (`Note: x`).
fn is_link(name: &str) -> bool {
    name.split_once(':').is_some_and(|(scheme, rest)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            && rest.starts_with(|c: char| !c.is_whitespace())
    })
}

/// The path `name` stands for (`/...`, `~` or `~/...`); None for a name.
fn path_of(name: &str, home: Option<&Path>) -> Option<PathBuf> {
    match name.strip_prefix('~') {
        Some("") => home.map(Path::to_path_buf),
        Some(rest) => home
            .map(|h| h.join(rest.strip_prefix('/').unwrap_or("")))
            .filter(|_| rest.starts_with('/')),
        None => name.starts_with('/').then(|| PathBuf::from(name)),
    }
}

/// The last part of a path, as the user sees it.
fn shown(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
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

/// The user's folders: the English name, and where it is.
fn folders(home: &Path, user_dirs: &str) -> Vec<(&'static str, PathBuf)> {
    let set = |key: &str| {
        let value = user_dirs
            .lines()
            .filter_map(|l| l.trim().split_once('='))
            .rfind(|(k, _)| *k == key)?
            .1
            .trim()
            .trim_matches('"');
        let path = match value.strip_prefix("$HOME") {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(value),
        };
        path.is_absolute().then_some(path)
    };
    FOLDERS
        .iter()
        .map(|(name, key)| (*name, set(key).unwrap_or_else(|| home.join(name))))
        // Set to the home folder itself: the user has no such folder.
        .filter(|(_, path)| path.components().ne(home.components()))
        .collect()
}

/// The keys and values of an entry itself, not of its extra actions. A
/// comment may come before it.
fn entry_keys(file: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut inside = false;
    file.lines().filter_map(move |line| {
        if line.starts_with('[') {
            inside = line.trim() == "[Desktop Entry]";
            return None;
        }
        let (key, value) = line.split_once('=').filter(|_| inside)?;
        Some((key.trim(), value.trim()))
    })
}

/// The program an Exec line starts, without its folder.
fn exec_program(exec: &str) -> Option<&str> {
    exec.split_whitespace()
        .next()
        .and_then(|p| p.trim_matches('"').rsplit('/').next())
}

/// The names one menu entry answers to, the shown one first. None for an
/// entry the menu of this desktop (`XDG_CURRENT_DESKTOP`) does not show.
fn entry_names(id: &str, file: &str, desktop: &str) -> Option<Vec<String>> {
    let here = |list: &str| {
        list.split(';')
            .any(|d| !d.is_empty() && desktop.split(':').any(|n| n == d))
    };
    let mut shown = None;
    let mut others = vec![id.to_string()];
    others.extend(id.rsplit('.').next().map(String::from));
    for (key, value) in entry_keys(file) {
        match key {
            "NoDisplay" | "Hidden" if value == "true" => return None,
            "Type" if value != "Application" => return None,
            "OnlyShowIn" if !here(value) => return None,
            "NotShowIn" if here(value) => return None,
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

pub fn resolve(
    name: &str,
    home: Option<&Path>,
    dirs: &[PathBuf],
    folders: &[(&'static str, PathBuf)],
    desktop: &str,
) -> Result<Target, String> {
    let name = name.trim();
    if is_link(name) {
        return Ok(Target::Link(name.to_string()));
    }
    if let Some(path) = path_of(name, home) {
        let name = shown(&path);
        return match path.is_dir() {
            true => Ok(Target::Folder(path, name)),
            false if path.exists() => Ok(Target::File(path, name)),
            false => Err(NOT_FOUND.into()),
        };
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
            let Some(names) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|f| entry_names(&id, &f, desktop))
            else {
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
    // By the name it has on this computer, or the English one.
    folders
        .iter()
        .find(|(_, path)| shown(path).to_lowercase() == wanted)
        .or_else(|| folders.iter().find(|(name, _)| name.to_lowercase() == wanted))
        .filter(|(_, path)| path.is_dir())
        .map(|(_, path)| Target::Folder(path.clone(), shown(path)))
        .ok_or_else(|| NOT_FOUND.into())
}

/// Whether an environment variable must not reach a started app: the token
/// that allows drive, and any model key or cloud sign-in a model uses.
fn private_var(name: &str) -> bool {
    name.starts_with("FREEFALL_")
        || name.ends_with("_API_KEY")
        || matches!(
            name,
            "AWS_BEARER_TOKEN_BEDROCK"
                | "AWS_ACCESS_KEY_ID" // not a secret, but AWS tools refuse half a key
                | "AWS_SECRET_ACCESS_KEY"
                | "AWS_SESSION_TOKEN"
                | "GOOGLE_OAUTH_ACCESS_TOKEN"
        )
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
/// name the entry gives for that and its own name. Its program only when the
/// entry gives none and starts it with nothing but the file to open: with
/// other arguments (`steam steam://rungameid/1`, `chrome --app-id=x`) the
/// program's windows are not this app's.
fn window_classes(id: &str, file: &str) -> Vec<String> {
    let value = |key: &str| entry_keys(file).find(|(k, _)| *k == key).map(|(_, v)| v);
    let class = value("StartupWMClass").filter(|c| !c.is_empty());
    let program = value("Exec")
        .filter(|e| class.is_none() && e.split_whitespace().skip(1).all(|a| a.starts_with('%')))
        .and_then(exec_program)
        // These start many different apps.
        .filter(|p| !["env", "sh", "bash", "flatpak", "snap", "java"].contains(p) && !p.starts_with("python"));
    let mut out: Vec<String> = [class, Some(id), program]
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
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(home.as_ref()?.join(".config")));
    // Without the file the folders have their English names.
    let user_dirs = config
        .and_then(|c| std::fs::read_to_string(c.join("user-dirs.dirs")).ok())
        .unwrap_or_default();
    let folders = home.as_deref().map(|h| folders(h, &user_dirs)).unwrap_or_default();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    let (kind, shown, tries): (_, _, Vec<(&str, Vec<std::ffi::OsString>)>) =
        match resolve(name, home.as_deref(), &dirs, &folders, &desktop)? {
            Target::Link(url) => {
                let draft = url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("mailto:"));
                let kind = if draft { "draft" } else { "url" };
                (kind, url.clone(), vec![("xdg-open", vec![url.into()])])
            }
            Target::File(path, shown) => ("url", shown, vec![("xdg-open", vec![path.into()])]),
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
    fn links_of_any_scheme_go_to_the_opener_whole() {
        let link = |u: &str| resolve(u, None, &[], &[], "");
        for url in [
            "https://youtube.com",
            "https://example.com/a/b?q=1&r=%20#top",
            "http://localhost:3000/dash?x=$(id)&y=`id`;z",
            "https://user@example.com:8443/",
            "mailto:a@example.com?subject=Hi%20there",
            "file:///etc/hosts",
            "ssh://host.com",
            "vscode:extension/x",
        ] {
            assert_eq!(link(url), Ok(Target::Link(url.into())), "{url}");
            assert_eq!(link(&format!(" {url} ")), Ok(Target::Link(url.into())), "{url}");
        }
        // Never an option of the opener, and never a link by accident.
        for name in [
            "-x",
            "--help",
            "--help:x",
            "-https://x.com",
            "Note: x",
            "1a:b",
            ":x",
            "x:",
            "",
        ] {
            assert_eq!(link(name), Err(NOT_FOUND.into()), "{name}");
        }
    }

    #[cfg(unix)] // these are Linux paths
    #[test]
    fn paths_open_files_and_folders_that_exist() {
        let root = std::env::temp_dir().join(format!("freefall-paths-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("my reports")).unwrap();
        fs::write(root.join("-rf.txt"), "x").unwrap();
        let find = |n: &str| resolve(n, Some(&root), &[], &[], "");
        let folder = Target::Folder(root.join("my reports"), "my reports".into());
        assert_eq!(find("~/my reports").as_ref(), Ok(&folder));
        assert_eq!(find(root.join("my reports").to_str().unwrap()).as_ref(), Ok(&folder));
        let file = Target::File(root.join("-rf.txt"), "-rf.txt".into());
        assert_eq!(find("~/-rf.txt").as_ref(), Ok(&file), "the whole path, so no option");
        assert_eq!(find("-rf.txt"), Err(NOT_FOUND.into()), "a name, not a path");
        assert!(matches!(find("~"), Ok(Target::Folder(p, _)) if p == root));
        assert_eq!(find("/"), Ok(Target::Folder("/".into(), "/".into())));
        for gone in ["~/nothing", "/nowhere/x", "~someone", "~someone/x"] {
            assert_eq!(find(gone), Err(NOT_FOUND.into()), "{gone}");
        }
        assert_eq!(
            resolve("~/x", None, &[], &[], ""),
            Err(NOT_FOUND.into()),
            "no home folder"
        );
        fs::remove_dir_all(root).unwrap();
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
        write(
            &system,
            "off",
            "Name=Shut Down\nExec=systemctl poweroff\nCategories=X-Leave;\n",
        );
        write(&system, "removed", "Name=Removed\n");
        write(&mine, "removed", "Name=Removed\nHidden=true\n");
        write(&system, "nameless", "Exec=x\n");
        fs::write(system.join("broken.desktop"), [0xff, 0xfe, 0x00]).unwrap();
        fs::create_dir_all(root.join("Downloads")).unwrap();
        let dirs = [mine, system.clone(), root.join("missing")];
        let folders = folders(&root, "");
        let find = |n: &str| resolve(n, None, &dirs, &folders, "");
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
        for (name, id) in [("htop", "htop"), ("shut down", "off")] {
            assert!(
                matches!(find(name), Ok(Target::App(p, _)) if p == system.join(format!("{id}.desktop"))),
                "{name}"
            );
        }
        for name in [
            "hidden",
            "removed",
            "nameless",
            "broken",
            "New Window",
            "nothing",
            "Music",
            "",
            "/nowhere/sh",
            "../../etc",
            "calculator --help",
        ] {
            assert_eq!(find(name), Err(NOT_FOUND.into()), "{name}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn folders_have_the_users_own_names() {
        let root = std::env::temp_dir().join(format!("freefall-folders-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Téléchargements")).unwrap();
        fs::create_dir_all(root.join("Music")).unwrap();
        let text = "# XDG_DOWNLOAD_DIR=\"$HOME/old\"\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n\
                    XDG_DESKTOP_DIR=\"$HOME/\"\nXDG_VIDEOS_DIR=\"relative\"\nXDG_PICTURES_DIR=\"/nowhere/Bilder\"\nbroken\n";
        let folders = folders(&root, text);
        let find = |n: &str| resolve(n, None, &[], &folders, "");
        let downloads = Target::Folder(root.join("Téléchargements"), "Téléchargements".into());
        assert_eq!(find("Downloads").as_ref(), Ok(&downloads));
        assert_eq!(find("téléchargements").as_ref(), Ok(&downloads));
        assert!(find("Music").is_ok(), "not in the file: its English name");
        assert_eq!(find("Desktop"), Err(NOT_FOUND.into()), "the home folder itself");
        for gone in ["Videos", "Pictures", "Bilder", "old", ""] {
            assert_eq!(find(gone), Err(NOT_FOUND.into()), "{gone}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn entries_of_another_desktop_are_not_apps() {
        let shown = |file: &str, desktop: &str| {
            entry_names(
                "x",
                &format!("#!/usr/bin/env xdg-open\n[Desktop Entry]\nName=X\n{file}\n"),
                desktop,
            )
            .is_some()
        };
        assert!(shown("Exec=x", ""));
        assert!(shown("OnlyShowIn=XFCE;GNOME;", "ubuntu:GNOME"));
        assert!(!shown("OnlyShowIn=XFCE;", "ubuntu:GNOME"));
        assert!(!shown("OnlyShowIn=XFCE;", ""));
        assert!(!shown("NotShowIn=KDE;GNOME", "ubuntu:GNOME"));
        assert!(shown("NotShowIn=KDE;", "") && shown("NotShowIn=", "GNOME"));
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
            ["calc", "org.gnome.calculator"]
        );
        assert_eq!(
            window_classes("a", "#!/usr/bin/env xdg-open\n\n[Desktop Entry]\nExec=b %f\n"),
            ["a", "b"],
            "a comment first"
        );
        // One program that shows many apps: its other windows are not this one.
        for shared in [
            "Exec=steam steam://rungameid/1",
            "Exec=/opt/google/chrome/google-chrome --app-id=abc",
            "StartupWMClass=org.gnome.Calculator\nExec=soffice",
        ] {
            assert_eq!(of(&format!("{shared}\n")), ["org.gnome.calculator"], "{shared}");
        }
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

    #[cfg(unix)] // these are Linux paths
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
        for key in [
            "FREEFALL_OWNER_TOKEN",
            "OPENAI_API_KEY",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
        ] {
            assert!(private_var(key));
        }
        for key in ["PATH", "DISPLAY", "AWS_PROFILE", "AWS_REGION"] {
            assert!(!private_var(key));
        }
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
