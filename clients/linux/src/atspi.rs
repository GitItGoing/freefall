//! AT-SPI accessibles to the core's normalized nodes, and the walk over one
//! application's tree.
//!
//! The walk is pure over [`Source`]: the real source talks D-Bus
//! (`atspi_dbus`, Linux only), tests use a scripted one. Rules it keeps:
//!
//! - Only the application whose D-Bus connection pid is the bound target
//!   (and whose /proc start time matches) is walked. Other applications'
//!   trees are never read: for them only the pid of the connection is asked.
//! - Password text is never read: no Text call is made on it, and nothing
//!   under it is walked or listed. The field itself is listed by role and
//!   frame only (`privacy::SECURE_ROLE`), and whether it has focus is read
//!   from its state set, so typing into it can be refused without a yes.
//! - Hidden subtrees (no SHOWING state) are skipped, and the walk is capped.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use freefall_client_core::backend::Focus;
use freefall_client_core::privacy::{AxNode, ProcessProbe, SECURE_ROLE, TargetBinding};

/// AT-SPI role name (Accessible.GetRoleName) to a normalized role. The second
/// value is true for protected text, listed by role and frame only.
pub fn role(name: &str) -> (&'static str, bool) {
    match name {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" => ("button", false),
        "text" | "entry" | "editbar" => ("field", false),
        "terminal" => ("terminal", false), // not a text field for the focus floor: Return runs a command
        "link" => ("link", false),
        "page tab" => ("tab", false),
        "menu item" | "check menu item" | "radio menu item" => ("menuitem", false),
        "table cell" => ("cell", false),
        "list item" | "table row" | "tree item" => ("row", false),
        "check box" => ("checkbox", false),
        "radio button" => ("radio", false),
        "combo box" => ("combobox", false),
        "slider" | "spin button" => ("slider", false),
        "label" | "static" | "paragraph" | "heading" | "caption" => ("text", false),
        "image" | "icon" => ("image", false),
        "frame" | "window" | "dialog" => ("window", false),
        _ => ("group", false),
    }
}

/// The name [`role`] knows for an element: its own, else the one its AtspiRole
/// number stands for. GTK 4 has names of its own ("text box", "checkbox") and
/// translates them; the numbers are the same everywhere.
fn known_name(number: u32, name: &str) -> &str {
    if role(name).0 != "group" {
        return name;
    }
    match number {
        7 => "check box",
        8 => "check menu item",
        11 => "combo box",
        16 => "dialog",
        23 => "frame",
        26 => "icon",
        27 => "image",
        29 => "label",
        32 => "list item",
        35 => "menu item",
        37 => "page tab",
        ROLE_PASSWORD_TEXT => "password text",
        43 | 129 => "push button",
        44 => "radio button",
        45 => "radio menu item",
        51 => "slider",
        52 => "spin button",
        56 => "table cell",
        60 => "terminal",
        61 => "text",
        62 => "toggle button",
        69 => "window",
        73 => "paragraph",
        77 => "editbar",
        79 => "entry",
        81 => "caption",
        83 => "heading",
        88 => "link",
        90 => "table row",
        91 => "tree item",
        116 => "static",
        _ => name,
    }
}

/// ATSPI_ROLE_PASSWORD_TEXT in AtspiRole (the numeric role, checked as well
/// as the name so a translated role name can not hide a password field).
pub const ROLE_PASSWORD_TEXT: u32 = 40;

/// AtspiRole values of a dialog, an alert and a file chooser: containers
/// whose title and text are the context of the buttons in them (checked as
/// well as the role names, which can be translated).
pub const ROLE_ALERT: u32 = 2;
pub const ROLE_DIALOG: u32 = 16;
pub const ROLE_FILE_CHOOSER: u32 = 19;

/// A dialog, alert or file chooser, by numeric role or role name. Web
/// dialogs (role="dialog", role="alertdialog") map to these in browsers.
pub fn is_dialog(role: u32, role_name: &str) -> bool {
    matches!(role, ROLE_ALERT | ROLE_DIALOG | ROLE_FILE_CHOOSER) || is_dialog_name(role_name)
}

fn is_dialog_name(role_name: &str) -> bool {
    matches!(role_name, "dialog" | "alert" | "file chooser")
}

/// AtspiStateType bits used here.
pub mod state {
    pub const ACTIVE: u32 = 1;
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
    pub const FOCUSED: u32 = 12;
    pub const SENSITIVE: u32 = 24;
    pub const SHOWING: u32 = 25;
    pub const VISIBLE: u32 = 30;
}

/// Whether `bit` is set in an AT-SPI state set (`au`, 32 states per word).
pub fn has_state(states: &[u32], bit: u32) -> bool {
    states
        .get((bit / 32) as usize)
        .is_some_and(|w| w & (1 << (bit % 32)) != 0)
}

#[derive(Debug, Clone, Default)]
pub struct Accessible {
    pub role_name: String,
    pub name: String,
    pub description: String,
    /// Text interface contents; never read for protected text.
    pub text: Option<String>,
    /// STATE_ENABLED / STATE_SENSITIVE.
    pub enabled: bool,
    /// STATE_FOCUSED.
    pub focused: bool,
    /// Component.GetExtents mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    /// A dialog, alert or file chooser by its numeric role (`is_dialog`);
    /// the role name is checked in `to_ax` too.
    pub dialog: bool,
    pub children: Vec<Accessible>,
}

/// Every accessible of one application shares its process, so the backend
/// passes the application's binding (D-Bus connection pid plus /proc start
/// time); the tree of any other application is never walked.
pub fn to_ax(a: &Accessible, app: TargetBinding) -> AxNode {
    let (role, secure) = role(&a.role_name);
    AxNode {
        role: role.to_string(),
        title: some(&a.name),
        label: some(&a.description),
        placeholder: None,
        id: None,
        value: if secure { None } else { a.text.clone() },
        enabled: a.enabled,
        secure,
        focused: a.focused,
        owner: Some(app),
        rect: a.rect,
        dialog: !secure && (a.dialog || is_dialog_name(&a.role_name)),
        children: if secure {
            Vec::new()
        } else {
            a.children.iter().map(|c| to_ax(c, app)).collect()
        },
    }
}

fn some(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

// ------------------------------------------------------------------ the walk

/// An accessible object: D-Bus unique name of its application plus object path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjRef {
    pub bus: String,
    pub path: String,
}

/// What one Accessible call batch returns for a node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeInfo {
    pub role: u32,
    pub role_name: String,
    pub name: String,
    pub description: String,
    pub states: Vec<u32>,
    pub interfaces: Vec<String>,
    /// Component.GetExtents in screen coordinates, when it has Component.
    pub extents: Option<[i32; 4]>,
}

impl NodeInfo {
    pub fn secure(&self) -> bool {
        self.role == ROLE_PASSWORD_TEXT || role(&self.role_name).1
    }
    pub fn has(&self, iface: &str) -> bool {
        self.interfaces
            .iter()
            .any(|i| i == iface || i.rsplit('.').next() == Some(iface))
    }
}

/// The D-Bus side of AT-SPI. The walk calls `text` only for nodes that are
/// not password text.
pub trait Source {
    /// Applications registered with the AT-SPI registry (their root objects).
    fn apps(&mut self) -> Result<Vec<ObjRef>, String>;
    /// Unix pid of the D-Bus connection that owns `bus`.
    fn pid(&mut self, bus: &str) -> Option<u32>;
    fn info(&mut self, obj: &ObjRef) -> Result<NodeInfo, String>;
    /// Only the numeric role and the state set: never a name, a text or an
    /// extent. Full-screen drive reads apps with nothing more than this.
    fn role_and_states(&mut self, obj: &ObjRef) -> Result<(u32, Vec<u32>), String>;
    fn children(&mut self, obj: &ObjRef) -> Result<Vec<ObjRef>, String>;
    /// Text interface contents, at most `max` characters.
    fn text(&mut self, obj: &ObjRef, max: i32) -> Option<String>;
    /// Application name (the root accessible's Name), for `--private`.
    fn app_name(&mut self, app: &ObjRef) -> Option<String> {
        self.info(app).ok().map(|i| i.name)
    }
    /// Action.DoAction on the first action named in `preferred`. An element
    /// with none of them is refused: action 0 could be anything.
    fn do_action(&mut self, obj: &ObjRef, preferred: &[&str]) -> Result<(), String>;
    fn grab_focus(&mut self, obj: &ObjRef) -> Result<(), String>;
    /// EditableText.InsertText at the caret (the end when there is none).
    fn insert_text(&mut self, obj: &ObjRef, text: &str) -> Result<(), String>;
}

pub const MAX_NODES: usize = 3000;
pub const MAX_DEPTH: usize = 48;
pub const MAX_TEXT: i32 = 500;
/// Actions tried in order for `press #N`, lowercase.
pub const PRESS_ACTIONS: [&str; 6] = ["click", "press", "activate", "toggle", "jump", "open"];
/// [`PRESS_ACTIONS`], then what Chromium and Electron apps (Chrome, Brave,
/// VS Code, Slack) call a click: "select" on a tab, "check" and "uncheck" on
/// a check box, and "doDefault" where the page gives no verb. They put
/// doDefault on every element (a paragraph, an image, a container), so these
/// are only a press on a control.
pub const CONTROL_PRESS_ACTIONS: [&str; 10] = [
    "click",
    "press",
    "activate",
    "toggle",
    "jump",
    "open",
    "select",
    "check",
    "uncheck",
    "dodefault",
];

/// The actions `press #N` may use on an element of normalized `role`
/// (from [`role`]): Chromium's names only on a button, link, tab, menu item,
/// check box or radio button.
pub fn press_actions(role: &str) -> &'static [&'static str] {
    match role {
        "button" | "link" | "tab" | "menuitem" | "checkbox" | "radio" => &CONTROL_PRESS_ACTIONS,
        _ => &PRESS_ACTIONS,
    }
}

/// Index of the first `preferred` action of an element with `count`
/// actions, matched on each action's untranslated name (Action.GetName).
/// GetActions and GetLocalizedName give the desktop language's name
/// ("Klicken" in German, "clicar" in Portuguese), which never matches the
/// English list. `untranslated(i)` is None when GetName fails; that index
/// then falls back to its name from GetActions, `localized[i]`.
pub fn press_action_index(
    count: usize,
    localized: &[String],
    mut untranslated: impl FnMut(i32) -> Option<String>,
    preferred: &[&str],
) -> Option<i32> {
    let names: Vec<String> = (0..count)
        .map(|i| {
            untranslated(i as i32)
                .or_else(|| localized.get(i).cloned())
                .unwrap_or_default()
                .to_lowercase()
        })
        .collect();
    preferred
        .iter()
        .find_map(|p| names.iter().position(|n| n == p))
        .map(|i| i as i32)
}

/// One listed element and the object it came from (for acting on it).
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub rect: [i64; 4],
    pub obj: ObjRef,
}

/// Screen extents to pixels of a frame that shows `region` at `frame` size.
pub fn to_frame(e: [i32; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let sx = frame[0] as f64 / region[2];
    let sy = frame[1] as f64 / region[3];
    [
        ((e[0] as f64 - region[0]) * sx).round() as i64,
        ((e[1] as f64 - region[1]) * sy).round() as i64,
        (e[2] as f64 * sx).round() as i64,
        (e[3] as f64 * sy).round() as i64,
    ]
}

/// The bound target's application roots: only connections whose pid is the
/// target and whose process start time still matches.
pub fn target_apps(
    src: &mut dyn Source,
    target: TargetBinding,
    probe: &dyn ProcessProbe,
) -> Result<Vec<ObjRef>, String> {
    let mut out = Vec::new();
    for app in src.apps()? {
        if src.pid(&app.bus) == Some(target.pid) && probe.start_time(target.pid) == Some(target.start_time) {
            out.push(app);
        }
    }
    Ok(out)
}

// ------------------------------------------------- focus without a target app

/// How much of the app in front is looked through for the focused element.
pub const FOCUS_NODES: usize = 4000;
pub const FOCUS_TIME: Duration = Duration::from_millis(2500);

/// The active windows of the applications `mine` accepts.
fn active_frames(src: &mut dyn Source, mine: &mut dyn FnMut(Option<u32>) -> bool) -> Result<Vec<ObjRef>, String> {
    let mut out = Vec::new();
    for app in src.apps()? {
        let pid = src.pid(&app.bus);
        if !mine(pid) {
            continue;
        }
        // One app that hangs or just quit does not hide the others.
        for w in src.children(&app).unwrap_or_default() {
            if src
                .role_and_states(&w)
                .is_ok_and(|(_, states)| has_state(&states, state::ACTIVE))
            {
                out.push(w);
            }
        }
    }
    Ok(out)
}

/// The one window that says it is active. None: no app says so, or more than
/// one does.
pub fn active_frame(src: &mut dyn Source) -> Result<Option<ObjRef>, String> {
    let mut frames = active_frames(src, &mut |_| true)?;
    Ok(if frames.len() == 1 { frames.pop() } else { None })
}

/// The longest field name reported.
const MAX_NAME: usize = 200;

/// What has the keyboard focus in the app in front: `front` is its pid, None
/// where only the apps know (Wayland). It looks for the element by roles and
/// states alone, and then reads the name of that one field (or of the dialog
/// around it), never a text. An error when no focused element is
/// found: a toolkit without accessibility, or an app too big to look through
/// in time.
pub fn focus(src: &mut dyn Source, front: Option<u32>) -> Result<Focus, String> {
    let frames = active_frames(src, &mut |pid| front.is_none() || pid == front)?;
    let [frame] = frames.as_slice() else {
        return Err(format!("{} windows say they are active, not one", frames.len()));
    };
    let deadline = Instant::now() + FOCUS_TIME;
    // Every element looked at, with the index of the one it is in.
    let mut seen: Vec<(ObjRef, Option<usize>)> = Vec::new();
    let mut focused: Vec<(usize, usize)> = Vec::new();
    let mut todo = vec![(frame.clone(), None, 0)];
    // A part that could not be read may hold the password field itself.
    let mut unread = None;
    while let Some((obj, parent, depth)) = todo.pop() {
        if seen.len() >= FOCUS_NODES || Instant::now() > deadline {
            return Err("the app in front is too big to look through for a password field".into());
        }
        let me = seen.len();
        seen.push((obj, parent));
        // Asked twice: an element that just went away is not a part of the
        // app that can not be read.
        let state = match src.role_and_states(&seen[me].0) {
            Err(_) => src.role_and_states(&seen[me].0),
            ok => ok,
        };
        let (role, states) = match state {
            Ok(s) => s,
            Err(why) => {
                unread = Some(why);
                continue;
            }
        };
        if depth > 0 && !has_state(&states, state::SHOWING) {
            continue;
        }
        if has_state(&states, state::FOCUSED) {
            // A container can carry the state next to the field in it, so
            // one password field among them decides.
            if role == ROLE_PASSWORD_TEXT {
                return Ok(Focus {
                    secure: true,
                    field: None,
                });
            }
            focused.push((depth, me));
        }
        match src.children(&seen[me].0) {
            Ok(kids) if kids.is_empty() => {}
            Ok(_) if depth >= MAX_DEPTH => unread = Some("it is nested too deep".into()),
            Ok(kids) => todo.extend(kids.into_iter().map(|c| (c, Some(me), depth + 1))),
            Err(why) => unread = Some(why),
        }
    }
    if let Some(why) = unread {
        return Err(format!("a part of the app in front could not be read: {why}"));
    }
    let deepest = *focused
        .iter()
        .max_by_key(|(depth, _)| *depth)
        .ok_or("the app in front does not say what has the keyboard focus")?;
    // Two of them next to each other: no guess which one gets the keys.
    let one = focused.iter().filter(|(depth, _)| *depth == deepest.0).count() == 1;
    Ok(Focus {
        secure: false,
        field: if one { field_name(src, &seen, deepest.1) } else { None },
    })
}

/// The role and name of a focused text field; None when it is something else.
/// A terminal is reported as a field: the safety gate asks before Return in a
/// field, and in a terminal Return runs the command.
fn field_name(src: &mut dyn Source, seen: &[(ObjRef, Option<usize>)], at: usize) -> Option<(String, String)> {
    let info = src.info(&seen[at].0).ok()?;
    let role = match role(known_name(info.role, &info.role_name)).0 {
        role @ ("field" | "combobox") => role,
        "terminal" => "field",
        // A page of a word processor, a text area a web page made itself.
        _ if has_state(&info.states, state::EDITABLE) => "field",
        _ => return None,
    };
    // Its name only. LibreOffice puts the text of a paragraph in the
    // description, and Qt names a drop-down list after the chosen entry.
    let mut name = some(&info.name).filter(|_| role != "combobox" || has_state(&info.states, state::EDITABLE));
    let mut around = seen[at].1;
    while name.is_none()
        && let Some(i) = around
    {
        // Else the dialog it is in. Never a window or a tab: some editors
        // name those after the first line of the text.
        let parent = src.info(&seen[i].0).ok();
        name = parent
            .filter(|p| is_dialog(p.role, &p.role_name))
            .and_then(|p| some(&p.name).or_else(|| some(&p.description)));
        around = seen[i].1;
    }
    let name = name.unwrap_or_default().chars().take(MAX_NAME).collect();
    Some((role.to_string(), name))
}

struct Walk<'a> {
    src: &'a mut dyn Source,
    target: TargetBinding,
    probe: &'a dyn ProcessProbe,
    /// Every bus name met so far, and whether it is the target's.
    buses: HashMap<String, bool>,
    region: [f64; 4],
    frame: [u32; 2],
    nodes: usize,
    listed: Vec<Listed>,
}

impl Walk<'_> {
    /// A child can live on another connection (an embedded plug, a
    /// misbehaving toolkit): it is walked only when that connection's pid
    /// is the target too.
    fn owned_by_target(&mut self, bus: &str) -> bool {
        if let Some(ok) = self.buses.get(bus) {
            return *ok;
        }
        let ok = self.src.pid(bus) == Some(self.target.pid)
            && self.probe.start_time(self.target.pid) == Some(self.target.start_time);
        self.buses.insert(bus.to_string(), ok);
        ok
    }

    fn node(&mut self, obj: &ObjRef, depth: usize) -> Option<Accessible> {
        if depth > MAX_DEPTH || self.nodes >= MAX_NODES {
            return None;
        }
        self.nodes += 1;
        let info = self.src.info(obj).ok()?;
        // The application root has no SHOWING state; below it, hidden
        // subtrees (other tabs, closed menus) are skipped.
        if depth > 0 && !has_state(&info.states, state::SHOWING) {
            return None;
        }
        let secure = info.secure();
        let rect = info
            .extents
            .map(|e| to_frame(e, self.region, self.frame))
            .unwrap_or([0, 0, 0, 0]);
        let role_name = if secure {
            "password text".to_string()
        } else {
            known_name(info.role, &info.role_name).to_string()
        };
        let (norm, _) = role(&role_name);
        // Password text: no Text call, no children, never listed.
        let text = if !secure && matches!(norm, "field" | "terminal") && info.has("Text") {
            self.src.text(obj, MAX_TEXT)
        } else {
            None
        };
        let enabled = has_state(&info.states, state::ENABLED) || has_state(&info.states, state::SENSITIVE);
        let mut a = Accessible {
            role_name,
            name: info.name.clone(),
            description: info.description.clone(),
            text,
            enabled,
            focused: has_state(&info.states, state::FOCUSED),
            rect,
            dialog: !secure && is_dialog(info.role, &info.role_name),
            children: Vec::new(),
        };
        if secure {
            // Listed by role and frame only (focus #N, press #N, a confirmed
            // type #N); its children are never asked for.
            self.listed.push(Listed {
                role: SECURE_ROLE.to_string(),
                title: None,
                label: None,
                rect,
                obj: obj.clone(),
            });
            return Some(a);
        }
        self.listed.push(Listed {
            role: norm.to_string(),
            title: some(&a.name),
            label: some(&a.description),
            rect,
            obj: obj.clone(),
        });
        for child in self.src.children(obj).unwrap_or_default() {
            if child.bus != obj.bus && !self.owned_by_target(&child.bus) {
                continue;
            }
            if let Some(c) = self.node(&child, depth + 1) {
                a.children.push(c);
            }
        }
        Some(a)
    }
}

/// Walk the target's applications into nodes (rects in frame pixels), and
/// the objects behind every listable node.
pub fn read_tree(
    src: &mut dyn Source,
    target: TargetBinding,
    probe: &dyn ProcessProbe,
    region: [f64; 4],
    frame: [u32; 2],
) -> Result<(Vec<AxNode>, Vec<Listed>), String> {
    let apps = target_apps(src, target, probe)?;
    let buses = apps.iter().map(|a| (a.bus.clone(), true)).collect();
    let mut w = Walk {
        src,
        target,
        probe,
        buses,
        region,
        frame,
        nodes: 0,
        listed: Vec::new(),
    };
    let mut roots = Vec::new();
    for app in &apps {
        if let Some(a) = w.node(app, 0) {
            roots.push(to_ax(&a, target));
        }
    }
    Ok((roots, w.listed))
}

/// The listed object an element of the table refers to (same role, title,
/// label and rect as the last walk saw).
pub fn find<'a>(
    listed: &'a [Listed],
    role: &str,
    title: Option<&String>,
    label: Option<&String>,
    rect: [i64; 4],
) -> Option<&'a Listed> {
    listed
        .iter()
        .find(|l| l.role == role && l.title.as_ref() == title && l.label.as_ref() == label && l.rect == rect)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use freefall_client_core::privacy::element_table;
    use std::collections::HashMap;

    #[test]
    fn a_press_is_found_whatever_the_desktop_language() {
        // #1142: GTK under LANG=de_DE names a button's action "Klicken" in
        // GetActions; GetName(0) still says "click".
        let localized = vec!["Klicken".to_string()];
        let untranslated = |i: i32| (i == 0).then(|| "click".to_string());
        assert_eq!(press_action_index(1, &localized, untranslated, &PRESS_ACTIONS), Some(0));

        // A check box under pt_BR: "alternar" is "toggle", and the
        // preferred order still holds across indexes.
        let localized = vec!["alternar".to_string(), "clicar".to_string()];
        let names = ["toggle", "click"];
        let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
        assert_eq!(press_action_index(2, &localized, untranslated, &PRESS_ACTIONS), Some(1));
    }

    #[test]
    fn a_chromium_control_is_pressed_by_its_default_action() {
        // Chromium lists "doDefault" then "showContextMenu" on buttons,
        // links and tabs; the context menu is never chosen.
        let localized = vec![String::new(), String::new()];
        let names = ["doDefault", "showContextMenu"];
        for r in [
            "push button",
            "toggle button",
            "link",
            "page tab",
            "menu item",
            "check box",
            "radio button",
        ] {
            let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
            let preferred = press_actions(role(r).0);
            assert_eq!(
                press_action_index(2, &localized, untranslated, preferred),
                Some(0),
                "{r}"
            );
        }
        let menu_only = |_: i32| Some("showContextMenu".to_string());
        let button = press_actions("button");
        assert_eq!(press_action_index(1, &[String::new()], menu_only, button), None);
    }

    #[test]
    fn a_control_keeps_every_ordinary_press_action() {
        // The control list repeats PRESS_ACTIONS: an action added there
        // must be added here too, or controls stop being pressed by it.
        let (ordinary, chromium) = CONTROL_PRESS_ACTIONS.split_at(PRESS_ACTIONS.len());
        assert_eq!(ordinary, PRESS_ACTIONS);
        assert_eq!(chromium, ["select", "check", "uncheck", "dodefault"]);
    }

    #[test]
    fn chromium_check_boxes_and_tabs_are_pressed_by_their_verb() {
        let pressed = |r: &str, name: &'static str| {
            let names = [name, "showContextMenu"];
            let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
            press_action_index(
                2,
                &[String::new(), String::new()],
                untranslated,
                press_actions(role(r).0),
            )
        };
        for (r, name) in [
            ("check box", "check"),
            ("check box", "uncheck"),
            ("radio button", "select"),
            ("page tab", "select"),
        ] {
            assert_eq!(pressed(r, name), Some(0), "{r}: {name}");
        }
        // Off a control "select" may only highlight a row or some text.
        assert_eq!(pressed("table row", "select"), None);
        assert_eq!(pressed("paragraph", "clickAncestor"), None);
    }

    #[test]
    fn an_ordinary_click_comes_before_the_default_action() {
        // A control that has both is pressed by its click, whatever the order.
        let localized = vec![String::new(), String::new()];
        let names = ["doDefault", "click"];
        let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
        assert_eq!(
            press_action_index(2, &localized, untranslated, press_actions("button")),
            Some(1)
        );
    }

    #[test]
    fn a_default_action_off_a_control_is_refused() {
        // Chromium puts doDefault on text, images, rows and containers too;
        // there it is not a press.
        let localized = vec![String::new(), String::new()];
        let names = ["doDefault", "showContextMenu"];
        for r in [
            "paragraph",
            "image",
            "list item",
            "table cell",
            "section",
            "document web",
            "entry",
            "combo box",
        ] {
            let untranslated = |i: i32| names.get(i as usize).map(|n| n.to_string());
            let preferred = press_actions(role(r).0);
            assert_eq!(press_action_index(2, &localized, untranslated, preferred), None, "{r}");
        }
        // Their ordinary press actions still work.
        let untranslated = |_: i32| Some("click".to_string());
        assert_eq!(
            press_action_index(1, &[String::new()], untranslated, press_actions("row")),
            Some(0)
        );
    }

    #[test]
    fn an_unknown_action_is_never_pressed_in_any_language() {
        // "Löschen" is "delete": no press-like name, so nothing is chosen,
        // even though it is action 0.
        let localized = vec!["Löschen".to_string()];
        let untranslated = |_: i32| Some("delete".to_string());
        assert_eq!(press_action_index(1, &localized, untranslated, &PRESS_ACTIONS), None);
        assert_eq!(press_action_index(0, &[], |_: i32| None, &PRESS_ACTIONS), None);
    }

    #[test]
    fn a_failed_get_name_falls_back_to_the_listed_name() {
        // An English desktop's listed names are the untranslated ones.
        let localized = vec!["expand".to_string(), "Press".to_string()];
        assert_eq!(
            press_action_index(2, &localized, |_: i32| None, &PRESS_ACTIONS),
            Some(1)
        );
    }

    #[test]
    fn a_terminal_is_not_a_text_field() {
        // The brain treats "field" as a text field that keeps focus; Return
        // in a terminal runs a command, so it gets its own role.
        assert_eq!(role("terminal"), ("terminal", false));
        assert_eq!(role("entry"), ("field", false));
    }

    #[test]
    fn protected_text_is_listed_by_role_and_frame_only() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            rect,
            ..Default::default()
        };
        let mut pw = acc("password text", "Password", [0, 30, 100, 20]);
        pw.text = Some("secret".into());
        let mut win = acc("frame", "Login", [0, 0, 300, 200]);
        win.children = vec![
            acc("entry", "User", [0, 0, 100, 20]),
            pw,
            acc("push button", "Log in", [0, 60, 80, 20]),
        ];
        let node = to_ax(&win, app);
        assert!(node.children[1].secure && node.children[1].value.is_none());
        let (table, _) = element_table(&[node], app, [300, 200]);
        let names: Vec<_> = table
            .iter()
            .map(|e| (e.role.as_str(), e.title.clone(), e.value.clone()))
            .collect();
        assert_eq!(
            names,
            [
                ("field", Some("User".to_string()), None),
                (SECURE_ROLE, None, None),
                ("button", Some("Log in".to_string()), None)
            ]
        );
        assert_eq!(role("spin button"), ("slider", false));
        assert_eq!(role("unknown thing"), ("group", false));
        // GTK 4's own names, also translated: the number says what it is.
        let by = |n: u32, name: &str| role(known_name(n, name));
        assert_eq!(by(61, "text box"), ("field", false));
        assert_eq!(by(61, "Textfeld"), ("field", false));
        assert_eq!(by(7, "checkbox"), ("checkbox", false));
        assert_eq!(by(ROLE_PASSWORD_TEXT, "Passworttext"), ("field", true));
        assert_eq!(by(39, "panel"), ("group", false));
        assert_eq!(by(9999, ""), ("group", false));
        // A name it knows wins: never less protected than the name says.
        assert_eq!(by(61, "password text"), ("field", true));
    }

    #[test]
    fn a_button_in_a_dialog_or_alert_carries_its_text() {
        let app = TargetBinding { pid: 3, start_time: 4 };
        let acc = |role: &str, name: &str, rect| Accessible {
            role_name: role.into(),
            name: name.into(),
            enabled: true,
            rect,
            ..Default::default()
        };
        for (role_name, numeric) in [
            ("dialog", false),
            ("alert", false),
            ("file chooser", false),
            ("Dialogfenster", true),
        ] {
            let mut d = acc(role_name, "Delete report?", [0, 0, 300, 200]);
            d.dialog = numeric; // a translated role name: the walk sets it from the numeric role
            d.children = vec![
                acc("label", "This cannot be undone.", [10, 10, 200, 20]),
                acc("push button", "OK", [10, 100, 80, 20]),
            ];
            let mut win = acc("frame", "Reports", [0, 0, 300, 200]);
            win.children = vec![acc("push button", "New", [200, 150, 80, 20]), d];
            let (table, _) = element_table(&[to_ax(&win, app)], app, [300, 200]);
            let by = |t: &str| {
                table
                    .iter()
                    .find(|e| e.title.as_deref() == Some(t))
                    .unwrap()
                    .dialog
                    .clone()
            };
            assert_eq!(
                by("OK").as_deref(),
                Some("Delete report? This cannot be undone."),
                "{role_name}"
            );
            assert_eq!(by("New"), None, "{role_name}: outside the dialog");
        }
        assert!(is_dialog(ROLE_DIALOG, "Dialog") && is_dialog(ROLE_ALERT, "") && is_dialog(ROLE_FILE_CHOOSER, ""));
        assert!(!is_dialog(23, "frame") && !is_dialog(39, "panel"));
    }

    /// A scripted AT-SPI bus: two applications, one of them the target.
    #[derive(Default)]
    pub struct FakeBus {
        pub pids: HashMap<String, u32>,
        pub nodes: HashMap<ObjRef, (NodeInfo, Vec<ObjRef>, Option<String>)>,
        pub text_reads: Vec<ObjRef>,
        pub info_reads: Vec<ObjRef>,
        pub state_reads: Vec<ObjRef>,
        pub acted: Vec<(String, ObjRef)>,
    }

    pub fn obj(bus: &str, path: &str) -> ObjRef {
        ObjRef {
            bus: bus.into(),
            path: path.into(),
        }
    }

    pub fn showing() -> Vec<u32> {
        vec![
            (1 << state::ENABLED) | (1 << state::SENSITIVE) | (1 << state::SHOWING) | (1 << state::VISIBLE),
            0,
        ]
    }

    impl FakeBus {
        #[allow(clippy::too_many_arguments)]
        pub fn add(
            &mut self,
            o: ObjRef,
            role_name: &str,
            role: u32,
            name: &str,
            ext: [i32; 4],
            kids: Vec<ObjRef>,
            text: Option<&str>,
        ) {
            let mut interfaces = vec![
                "org.a11y.atspi.Accessible".to_string(),
                "org.a11y.atspi.Component".to_string(),
            ];
            if text.is_some() {
                interfaces.push("org.a11y.atspi.Text".into());
                interfaces.push("org.a11y.atspi.EditableText".into());
            }
            let info = NodeInfo {
                role,
                role_name: role_name.into(),
                name: name.into(),
                description: String::new(),
                states: if role_name == "application" {
                    vec![0, 0]
                } else {
                    showing()
                },
                interfaces,
                extents: Some(ext),
            };
            self.nodes.insert(o, (info, kids, text.map(str::to_string)));
        }

        /// Target app `:1.5` (pid 10): window > [Name entry, password, Go button, hidden panel > secret button,
        /// a plug embedded from the other app, a plug on the target's second connection `:1.7`].
        /// Other app `:1.9` (pid 20): one button.
        pub fn fixture() -> FakeBus {
            let mut b = FakeBus::default();
            b.pids.insert(":1.5".into(), 10);
            b.pids.insert(":1.7".into(), 10);
            b.pids.insert(":1.9".into(), 20);
            let root = "/org/a11y/atspi/accessible/root";
            b.add(
                obj(":1.5", root),
                "application",
                75,
                "gtk_fixture",
                [0, 0, 0, 0],
                vec![obj(":1.5", "/w")],
                None,
            );
            b.add(
                obj(":1.5", "/w"),
                "frame",
                23,
                "Freefall Fixture",
                [100, 100, 400, 300],
                vec![
                    obj(":1.5", "/name"),
                    obj(":1.5", "/pw"),
                    obj(":1.5", "/go"),
                    obj(":1.5", "/hidden"),
                    obj(":1.9", "/b"),
                    obj(":1.7", "/plug"),
                ],
                None,
            );
            b.add(
                obj(":1.7", "/plug"),
                "push button",
                43,
                "Plug",
                [110, 210, 80, 30],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/name"),
                "text",
                61,
                "Name",
                [110, 110, 200, 24],
                vec![],
                Some("Ada"),
            );
            b.add(
                obj(":1.5", "/pw"),
                "password text",
                ROLE_PASSWORD_TEXT,
                "Password",
                [110, 140, 200, 24],
                vec![obj(":1.5", "/pw/inner")],
                Some("hunter2"),
            );
            b.add(
                obj(":1.5", "/pw/inner"),
                "label",
                29,
                "inner",
                [110, 140, 10, 10],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/go"),
                "push button",
                43,
                "Go",
                [110, 170, 80, 30],
                vec![],
                None,
            );
            b.add(
                obj(":1.5", "/hidden"),
                "panel",
                39,
                "Hidden",
                [0, 0, 10, 10],
                vec![obj(":1.5", "/secret")],
                None,
            );
            b.nodes.get_mut(&obj(":1.5", "/hidden")).unwrap().0.states = vec![1 << state::ENABLED, 0];
            b.add(
                obj(":1.5", "/secret"),
                "push button",
                43,
                "Secret",
                [0, 0, 10, 10],
                vec![],
                None,
            );
            b.add(
                obj(":1.9", root),
                "application",
                75,
                "other",
                [0, 0, 0, 0],
                vec![obj(":1.9", "/b")],
                None,
            );
            b.add(
                obj(":1.9", "/b"),
                "push button",
                43,
                "Other app",
                [0, 0, 50, 20],
                vec![],
                None,
            );
            b
        }
    }

    impl Source for FakeBus {
        fn apps(&mut self) -> Result<Vec<ObjRef>, String> {
            let root = "/org/a11y/atspi/accessible/root";
            let mut apps: Vec<ObjRef> = self
                .pids
                .keys()
                .map(|b| obj(b, root))
                .filter(|o| self.nodes.contains_key(o))
                .collect();
            apps.sort_by(|a, b| a.bus.cmp(&b.bus));
            Ok(apps)
        }
        fn pid(&mut self, bus: &str) -> Option<u32> {
            self.pids.get(bus).copied()
        }
        fn role_and_states(&mut self, o: &ObjRef) -> Result<(u32, Vec<u32>), String> {
            self.state_reads.push(o.clone());
            let (info, _, _) = self.nodes.get(o).ok_or("gone")?;
            Ok((info.role, info.states.clone()))
        }

        fn info(&mut self, o: &ObjRef) -> Result<NodeInfo, String> {
            self.info_reads.push(o.clone());
            self.nodes.get(o).map(|n| n.0.clone()).ok_or("gone".into())
        }
        fn children(&mut self, o: &ObjRef) -> Result<Vec<ObjRef>, String> {
            self.nodes.get(o).map(|n| n.1.clone()).ok_or("gone".into())
        }
        fn text(&mut self, o: &ObjRef, _max: i32) -> Option<String> {
            self.text_reads.push(o.clone());
            self.nodes.get(o).and_then(|n| n.2.clone())
        }
        fn do_action(&mut self, o: &ObjRef, _preferred: &[&str]) -> Result<(), String> {
            self.acted.push(("press".into(), o.clone()));
            Ok(())
        }
        fn grab_focus(&mut self, o: &ObjRef) -> Result<(), String> {
            self.acted.push(("focus".into(), o.clone()));
            Ok(())
        }
        fn insert_text(&mut self, o: &ObjRef, text: &str) -> Result<(), String> {
            self.acted.push((format!("insert {text}"), o.clone()));
            Ok(())
        }
    }

    pub struct Alive(pub HashMap<u32, u64>);
    impl ProcessProbe for Alive {
        fn start_time(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
    }

    #[test]
    fn walks_only_the_target_and_never_reads_password_text() {
        let mut bus = FakeBus::fixture();
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7), (20, 9)]));
        // Frame shows global [100,100,400,300] at 800x600 (scale 2).
        let (roots, listed) = read_tree(&mut bus, target, &probe, [100.0, 100.0, 400.0, 300.0], [800, 600]).unwrap();
        assert!(
            bus.info_reads.iter().all(|o| o.bus != ":1.9"),
            "the other app's objects are never read, even embedded"
        );
        assert!(
            bus.info_reads.contains(&obj(":1.7", "/plug")),
            "the target's own second connection is read"
        );
        assert_eq!(
            bus.text_reads,
            vec![obj(":1.5", "/name")],
            "password text is never read"
        );
        assert!(
            !bus.info_reads.contains(&obj(":1.5", "/pw/inner")),
            "nothing under a password field is walked"
        );
        assert!(
            !bus.info_reads.contains(&obj(":1.5", "/secret")),
            "hidden subtrees are skipped"
        );
        let (table, _) = freefall_client_core::privacy::element_table(&roots, target, [800, 600]);
        let rows: Vec<_> = table
            .iter()
            .map(|e| (e.role.as_str(), e.title.clone(), e.value.clone(), [e.x, e.y, e.w, e.h]))
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    "field",
                    Some("Name".to_string()),
                    Some("Ada".to_string()),
                    [20, 20, 400, 48]
                ),
                // The password field: role and frame, no name, no value.
                ("password", None, None, [20, 80, 400, 48]),
                ("button", Some("Go".to_string()), None, [20, 140, 160, 60]),
                ("button", Some("Plug".to_string()), None, [20, 220, 160, 60]),
            ]
        );
        let go = find(&listed, "button", Some(&"Go".to_string()), None, [20, 140, 160, 60]).unwrap();
        assert_eq!(go.obj, obj(":1.5", "/go"));
        assert!(find(&listed, "field", Some(&"Password".to_string()), None, [20, 80, 400, 48]).is_none());
        let pw = find(&listed, "password", None, None, [20, 80, 400, 48]).unwrap();
        assert_eq!(pw.obj, obj(":1.5", "/pw"));
        let wire = serde_json::to_string(&table).unwrap();
        assert!(!wire.contains("hunter2") && !wire.contains("Password") && !wire.contains("inner"));
        // Not focused yet: typing lands nowhere secure; a click on it does.
        use freefall_client_core::privacy::types_into_secure;
        assert!(!types_into_secure(&roots, target, None));
        assert!(types_into_secure(&roots, target, Some((30, 100))));
        assert!(
            !types_into_secure(&roots, target, Some((30, 30))),
            "a click in the Name field"
        );

        // STATE_FOCUSED on the password field: typing lands there.
        let mut bus = FakeBus::fixture();
        bus.nodes.get_mut(&obj(":1.5", "/pw")).unwrap().0.states[0] |= 1 << state::FOCUSED;
        let (roots, _) = read_tree(&mut bus, target, &probe, [100.0, 100.0, 400.0, 300.0], [800, 600]).unwrap();
        assert!(types_into_secure(&roots, target, None));
        assert!(bus.text_reads.iter().all(|o| o.path != "/pw"), "still never read");

        // A reused pid (other start time) reads nothing at all.
        let mut bus = FakeBus::fixture();
        let reused = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let (roots, listed) = read_tree(&mut bus, reused, &probe, [0.0, 0.0, 10.0, 10.0], [10, 10]).unwrap();
        assert!(roots.is_empty() && listed.is_empty() && bus.info_reads.is_empty());
    }

    #[test]
    fn the_walk_marks_a_dialog_by_its_numeric_role() {
        // A translated role name: the numeric role still makes it a dialog.
        let mut bus = FakeBus::fixture();
        bus.add(
            obj(":1.5", "/dlg"),
            "Dialogfenster",
            ROLE_DIALOG,
            "Delete report?",
            [150, 150, 200, 100],
            vec![obj(":1.5", "/dlg/msg"), obj(":1.5", "/dlg/ok")],
            None,
        );
        bus.add(
            obj(":1.5", "/dlg/msg"),
            "label",
            29,
            "This cannot be undone.",
            [160, 160, 150, 20],
            vec![],
            None,
        );
        bus.add(
            obj(":1.5", "/dlg/ok"),
            "push button",
            43,
            "OK",
            [160, 200, 60, 20],
            vec![],
            None,
        );
        bus.nodes
            .get_mut(&obj(":1.5", "/w"))
            .unwrap()
            .1
            .push(obj(":1.5", "/dlg"));
        let target = TargetBinding { pid: 10, start_time: 7 };
        let probe = Alive(HashMap::from([(10, 7)]));
        let (roots, _) = read_tree(&mut bus, target, &probe, [100.0, 100.0, 400.0, 300.0], [400, 300]).unwrap();
        let (table, _) = element_table(&roots, target, [400, 300]);
        let dialog = |t: &str| {
            table
                .iter()
                .find(|e| e.title.as_deref() == Some(t))
                .unwrap()
                .dialog
                .clone()
        };
        assert_eq!(dialog("OK").as_deref(), Some("Delete report? This cannot be undone."));
        assert_eq!(dialog("Go"), None);
    }

    #[test]
    fn states_and_mapping() {
        assert!(has_state(&showing(), state::SHOWING));
        assert!(!has_state(&[0, 0], state::ENABLED));
        assert!(!has_state(&[], state::ENABLED));
        assert!(has_state(&[0, 1], 32));
        assert_eq!(
            to_frame([150, 150, 10, 10], [100.0, 100.0, 200.0, 200.0], [400, 400]),
            [100, 100, 20, 20]
        );
        let info = NodeInfo {
            role: ROLE_PASSWORD_TEXT,
            role_name: "Passworttext".into(),
            ..Default::default()
        };
        assert!(info.secure(), "the numeric role wins over a translated name");
    }

    fn set(b: &mut FakeBus, bus: &str, path: &str, bits: &[u32]) {
        let states = &mut b.nodes.get_mut(&obj(bus, path)).unwrap().0.states;
        for bit in bits {
            states[(bit / 32) as usize] |= 1 << (bit % 32);
        }
    }

    fn field(name: &str) -> Result<Focus, String> {
        Ok(Focus {
            secure: false,
            field: Some(("field".into(), name.into())),
        })
    }

    #[test]
    fn drive_learns_which_field_has_the_focus_and_no_text() {
        let root = "/org/a11y/atspi/accessible/root";
        let secure = Ok(Focus {
            secure: true,
            field: None,
        });
        let mut b = FakeBus::fixture();
        assert!(focus(&mut b, Some(10)).is_err(), "no window says it is active");
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        assert!(focus(&mut b, Some(10)).is_err(), "no focused element: ask");
        assert!(b.info_reads.is_empty(), "no name is read on the way");
        set(&mut b, ":1.5", "/name", &[state::FOCUSED]);
        assert_eq!(focus(&mut b, Some(10)), field("Name"));
        assert_eq!(b.info_reads, [obj(":1.5", "/name")], "the name of that one field");
        assert_eq!(
            focus(&mut b, None),
            field("Name"),
            "Wayland: the apps say who is active"
        );
        // The app in front is another one, or one without accessibility.
        assert!(focus(&mut b, Some(20)).is_err());
        assert!(focus(&mut b, Some(999)).is_err());
        // A field without a name does not take the window's: an editor's
        // title can be the first line of the text.
        b.nodes.get_mut(&obj(":1.5", "/name")).unwrap().0.name = " ".into();
        assert_eq!(focus(&mut b, Some(10)), field(""));
        // It takes the one of a dialog around it.
        b.nodes.get_mut(&obj(":1.5", "/w")).unwrap().0.role_name = "dialog".into();
        b.nodes.get_mut(&obj(":1.5", "/w")).unwrap().0.role = ROLE_DIALOG;
        assert_eq!(focus(&mut b, Some(10)), field("Freefall Fixture"));
        // Two at once: no guess.
        set(&mut b, ":1.5", "/go", &[state::FOCUSED]);
        assert_eq!(focus(&mut b, Some(10)), Ok(Focus::default()));
        // A window that keeps the state next to the password field in it.
        set(&mut b, ":1.5", "/w", &[state::FOCUSED]);
        set(&mut b, ":1.5", "/pw", &[state::FOCUSED]);
        b.info_reads.clear();
        assert_eq!(focus(&mut b, Some(10)), secure);
        assert!(
            b.text_reads.is_empty() && b.info_reads.is_empty(),
            "nothing of a password field"
        );
        // A page of a word processor: not a "text" by role, but editable.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/go", &[state::FOCUSED, state::EDITABLE]);
        assert!(matches!(focus(&mut b, Some(10)), Ok(Focus { field: Some((r, _)), .. }) if r == "field"));
        // A terminal: Return runs the command there, as in any field.
        b.nodes.get_mut(&obj(":1.5", "/go")).unwrap().0.role_name = "terminal".into();
        assert!(matches!(focus(&mut b, Some(10)), Ok(Focus { field: Some((r, _)), .. }) if r == "field"));
        // LibreOffice describes a paragraph with its text: not a name.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/name", &[state::FOCUSED, state::EDITABLE]);
        let info = &mut b.nodes.get_mut(&obj(":1.5", "/name")).unwrap().0;
        info.name = String::new();
        info.description = "Dear Ada, the diagnosis".into();
        assert_eq!(focus(&mut b, Some(10)), field(""));
        // A drop-down list is named after what is chosen in it, unless one
        // can type in it.
        let info = &mut b.nodes.get_mut(&obj(":1.5", "/name")).unwrap().0;
        (info.role_name, info.name) = ("combo box".into(), "Divorced".into());
        info.description = String::new();
        let combo = |name: &str| {
            Ok(Focus {
                secure: false,
                field: Some(("combobox".into(), name.into())),
            })
        };
        assert_eq!(focus(&mut b, Some(10)), combo("Divorced"), "editable: a real name");
        b.nodes.get_mut(&obj(":1.5", "/name")).unwrap().0.states[0] &= !(1 << state::EDITABLE);
        assert_eq!(focus(&mut b, Some(10)), combo(""));
        // A button: Space would press it, and its name alone is not enough.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE, state::FOCUSED]);
        set(&mut b, ":1.5", "/go", &[state::FOCUSED]);
        assert_eq!(focus(&mut b, Some(10)), Ok(Focus::default()));
        // A focused field in a hidden panel (another tab) is not in use.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/pw", &[state::FOCUSED]);
        b.nodes.get_mut(&obj(":1.5", "/pw")).unwrap().0.states[0] &= !(1 << state::SHOWING);
        assert!(focus(&mut b, Some(10)).is_err());
        // Two windows that both say they are active: no guess.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/name", &[state::FOCUSED]);
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        assert_eq!(active_frame(&mut b).unwrap(), Some(obj(":1.5", "/w")));
        let kids = &mut b.nodes.get_mut(&obj(":1.9", root)).unwrap().1;
        kids.push(obj(":1.9", "/b"));
        set(&mut b, ":1.9", "/b", &[state::ACTIVE]);
        assert!(focus(&mut b, None).is_err());
        assert_eq!(active_frame(&mut b).unwrap(), None);
    }

    #[test]
    fn a_part_that_can_not_be_read_may_hold_the_password_field() {
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/name", &[state::FOCUSED]);
        assert_eq!(focus(&mut b, Some(10)), field("Name"));
        let kids = &mut b.nodes.get_mut(&obj(":1.5", "/w")).unwrap().1;
        kids.push(obj(":1.5", "/ghost"));
        assert!(focus(&mut b, Some(10)).unwrap_err().contains("could not be read"));
        // The password field itself was found all the same.
        set(&mut b, ":1.5", "/pw", &[state::FOCUSED]);
        assert!(focus(&mut b, Some(10)).unwrap().secure);
        // So may a part below the depth it looks at.
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/name", &[state::FOCUSED]);
        let deep = |i: usize| obj(":1.5", &format!("/deep{i}"));
        for i in 0..=MAX_DEPTH {
            b.add(deep(i), "panel", 39, "", [0, 0, 10, 10], vec![deep(i + 1)], None);
        }
        b.nodes.get_mut(&obj(":1.5", "/w")).unwrap().1.push(deep(0));
        assert!(focus(&mut b, Some(10)).unwrap_err().contains("too deep"));
    }

    #[test]
    fn an_app_too_big_or_looping_is_an_error_in_time() {
        let mut b = FakeBus::fixture();
        set(&mut b, ":1.5", "/w", &[state::ACTIVE]);
        set(&mut b, ":1.5", "/name", &[state::FOCUSED]);
        // Every button lists itself twice: the walk would never end.
        let go = obj(":1.5", "/go");
        b.nodes.get_mut(&go).unwrap().1 = vec![go.clone(), go.clone()];
        assert!(focus(&mut b, Some(10)).unwrap_err().contains("too big"));
        assert!(b.state_reads.len() <= FOCUS_NODES + 10);
    }
}
