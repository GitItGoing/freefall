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
//!   frame only (`privacy::SECURE_ROLE`).
//! - Hidden subtrees (no SHOWING state) are skipped, and the walk is capped.

use std::collections::HashMap;

use freefall_client_core::privacy::{AxNode, ProcessProbe, SECURE_ROLE, TargetBinding};

/// AT-SPI role name (Accessible.GetRoleName) to a normalized role. The second
/// value is true for protected text, listed by role and frame only.
pub fn role(name: &str) -> (&'static str, bool) {
    match name {
        "password text" => ("field", true),
        "push button" | "toggle button" | "button" => ("button", false),
        "text" | "entry" | "editbar" => ("field", false),
        "terminal" => ("terminal", false), // not a text field: Return runs a command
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
    pub const EDITABLE: u32 = 7;
    pub const ENABLED: u32 = 8;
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

/// What a node says about itself.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeInfo {
    pub role: u32,
    pub role_name: String,
    pub name: String,
    pub description: String,
    pub interfaces: Vec<String>,
}

/// What to ask a node next, now that its role is known.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Want {
    pub extents: bool,
    pub children: bool,
    pub text: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inside {
    /// Component.GetExtents in screen coordinates.
    pub extents: Option<[i32; 4]>,
    pub children: Vec<ObjRef>,
    /// Text interface contents, at most [`MAX_TEXT`] characters.
    pub text: Option<String>,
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

/// The D-Bus side of AT-SPI. The three reads take many nodes at once, so the
/// answers are waited for together. In them None is a node that is gone or
/// does not answer that; an error is an app or a bus that does not answer at
/// all. The walk asks for text and children only of nodes that are not
/// password text.
pub trait Source {
    /// Applications registered with the AT-SPI registry (their root objects).
    fn apps(&mut self) -> Result<Vec<ObjRef>, String>;
    /// Unix pid of the D-Bus connection that owns `bus`.
    fn pid(&mut self, bus: &str) -> Option<u32>;
    fn states(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<Vec<u32>>>, String>;
    fn infos(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<NodeInfo>>, String>;
    fn insides(&mut self, asks: &[(ObjRef, Want)]) -> Result<Vec<Inside>, String>;
    /// Action.DoAction on the first action named in `preferred`. An element
    /// with none of them is refused: action 0 could be anything.
    fn do_action(&mut self, obj: &ObjRef, preferred: &[&str]) -> Result<(), String>;
    fn grab_focus(&mut self, obj: &ObjRef) -> Result<(), String>;
    /// EditableText.InsertText at the caret (the end when there is none).
    fn insert_text(&mut self, obj: &ObjRef, text: &str) -> Result<(), String>;
}

pub const MAX_NODES: usize = 3000;
/// Nodes read together. The first ones in reading order go first, so a tree
/// over MAX_NODES still loses its end and not its depth.
const BATCH: usize = 256;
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

/// One node of the walk. `read` is None until it was read, and stays None
/// for one that is hidden or gone.
struct Node {
    obj: ObjRef,
    depth: usize,
    read: Option<(Accessible, Listed)>,
    children: Vec<usize>,
}

struct Walk<'a> {
    src: &'a mut dyn Source,
    target: TargetBinding,
    probe: &'a dyn ProcessProbe,
    /// Every bus name met so far, and whether it is the target's.
    buses: HashMap<String, bool>,
    region: [f64; 4],
    frame: [u32; 2],
    nodes: Vec<Node>,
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

    fn add(&mut self, obj: ObjRef, depth: usize) -> usize {
        self.nodes.push(Node {
            obj,
            depth,
            read: None,
            children: Vec::new(),
        });
        self.nodes.len() - 1
    }

    /// Read everything under `roots`, a batch at a time.
    fn run(&mut self, roots: &[usize]) -> Result<(), String> {
        // The next node in reading order is the last one.
        let mut todo: Vec<usize> = roots.iter().rev().copied().collect();
        let mut asked = 0;
        while !todo.is_empty() && asked < MAX_NODES {
            let n = todo.len().min(BATCH).min(MAX_NODES - asked);
            let batch = todo.split_off(todo.len() - n);
            asked += n;
            self.read(&batch)?;
            for i in batch {
                todo.extend(self.nodes[i].children.iter().rev());
            }
        }
        Ok(())
    }

    fn read(&mut self, batch: &[usize]) -> Result<(), String> {
        let objs: Vec<ObjRef> = batch.iter().map(|i| self.nodes[*i].obj.clone()).collect();
        let states = self.src.states(&objs)?;
        // The application root has no SHOWING state; below it, hidden
        // subtrees (other tabs, closed menus) are skipped.
        let shown: Vec<(usize, Vec<u32>)> = batch
            .iter()
            .zip(states)
            .filter_map(|(i, s)| Some((*i, s?)))
            .filter(|(i, s)| self.nodes[*i].depth == 0 || has_state(s, state::SHOWING))
            .collect();
        let objs: Vec<ObjRef> = shown.iter().map(|(i, _)| self.nodes[*i].obj.clone()).collect();
        let infos = self.src.infos(&objs)?;
        let mut asks = Vec::new();
        let mut known = Vec::new();
        for (((i, states), obj), info) in shown.into_iter().zip(objs).zip(infos) {
            let Some(info) = info else { continue };
            let secure = info.secure();
            let role_name = if secure {
                "password text"
            } else {
                known_name(info.role, &info.role_name)
            }
            .to_string();
            let (norm, _) = role(&role_name);
            // Password text: no Text call, no children, never listed.
            let want = Want {
                extents: info.has("Component"),
                children: !secure,
                text: !secure && matches!(norm, "field" | "terminal") && info.has("Text"),
            };
            asks.push((obj, want));
            known.push((i, states, info, role_name, norm));
        }
        let insides = self.src.insides(&asks)?;
        for (((i, states, info, role_name, norm), (obj, _)), inside) in known.into_iter().zip(asks).zip(insides) {
            let secure = info.secure();
            let rect = inside
                .extents
                .map(|e| to_frame(e, self.region, self.frame))
                .unwrap_or([0, 0, 0, 0]);
            // A password field is listed by role and frame only (focus #N,
            // press #N, type #N).
            let listed = Listed {
                role: if secure { SECURE_ROLE } else { norm }.to_string(),
                title: some(&info.name).filter(|_| !secure),
                label: some(&info.description).filter(|_| !secure),
                rect,
                obj: obj.clone(),
            };
            let read = Accessible {
                role_name,
                enabled: has_state(&states, state::ENABLED) || has_state(&states, state::SENSITIVE),
                rect,
                dialog: !secure && is_dialog(info.role, &info.role_name),
                name: info.name,
                description: info.description,
                text: inside.text,
                children: Vec::new(),
            };
            self.nodes[i].read = Some((read, listed));
            let depth = self.nodes[i].depth + 1;
            if depth > MAX_DEPTH {
                continue;
            }
            for child in inside.children {
                if child.bus == obj.bus || self.owned_by_target(&child.bus) {
                    let c = self.add(child, depth);
                    self.nodes[i].children.push(c);
                }
            }
        }
        Ok(())
    }

    /// The tree under `i`, and its objects in reading order.
    fn take(&mut self, i: usize, listed: &mut Vec<Listed>) -> Option<Accessible> {
        let (mut a, l) = self.nodes[i].read.take()?;
        listed.push(l);
        for c in std::mem::take(&mut self.nodes[i].children) {
            a.children.extend(self.take(c, listed));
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
        nodes: Vec::new(),
    };
    let roots: Vec<usize> = apps.into_iter().map(|app| w.add(app, 0)).collect();
    w.run(&roots)?;
    let mut listed = Vec::new();
    let trees = roots
        .into_iter()
        .filter_map(|r| w.take(r, &mut listed))
        .collect::<Vec<_>>();
    Ok((trees.iter().map(|a| to_ax(a, target)).collect(), listed))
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

    /// Info, children, text, states and extents.
    type FakeNode = (NodeInfo, Vec<ObjRef>, Option<String>, Vec<u32>, [i32; 4]);

    /// A scripted AT-SPI bus: two applications, one of them the target.
    #[derive(Default, Clone)]
    pub struct FakeBus {
        pub pids: HashMap<String, u32>,
        pub nodes: HashMap<ObjRef, FakeNode>,
        pub text_reads: Vec<ObjRef>,
        /// Every node anything was asked of, and those asked for more than
        /// their states.
        pub state_reads: Vec<ObjRef>,
        pub info_reads: Vec<ObjRef>,
        pub child_reads: Vec<ObjRef>,
        /// Closed right after its states were read.
        pub closes: Option<ObjRef>,
        /// The app answers this many more reads, then none.
        pub answers: Option<usize>,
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
                interfaces,
            };
            let states = if role_name == "application" {
                vec![0, 0]
            } else {
                showing()
            };
            self.nodes
                .insert(o, (info, kids, text.map(str::to_string), states, ext));
        }

        fn answer(&mut self) -> Result<(), String> {
            if let Some(left) = self.answers.as_mut() {
                *left = left.checked_sub(1).ok_or("at-spi: the app does not answer")?;
            }
            Ok(())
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
            b.nodes.get_mut(&obj(":1.5", "/hidden")).unwrap().3 = vec![1 << state::ENABLED, 0];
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
        fn states(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<Vec<u32>>>, String> {
            self.answer()?;
            self.state_reads.extend_from_slice(objs);
            let states = objs.iter().map(|o| self.nodes.get(o).map(|n| n.3.clone())).collect();
            if let Some(gone) = &self.closes {
                self.nodes.remove(gone);
            }
            Ok(states)
        }
        fn infos(&mut self, objs: &[ObjRef]) -> Result<Vec<Option<NodeInfo>>, String> {
            self.answer()?;
            self.info_reads.extend_from_slice(objs);
            Ok(objs.iter().map(|o| self.nodes.get(o).map(|n| n.0.clone())).collect())
        }
        fn insides(&mut self, asks: &[(ObjRef, Want)]) -> Result<Vec<Inside>, String> {
            self.answer()?;
            let mut out = Vec::new();
            for (o, want) in asks {
                if want.text {
                    self.text_reads.push(o.clone());
                }
                if want.children {
                    self.child_reads.push(o.clone());
                }
                out.push(self.nodes.get(o).map_or_else(Inside::default, |n| Inside {
                    extents: want.extents.then_some(n.4),
                    children: if want.children { n.1.clone() } else { Vec::new() },
                    text: n.2.clone().filter(|_| want.text),
                }));
            }
            Ok(out)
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
            bus.state_reads.iter().all(|o| o.bus != ":1.9"),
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
            !bus.state_reads.contains(&obj(":1.5", "/pw/inner")) && !bus.child_reads.contains(&obj(":1.5", "/pw")),
            "nothing under a password field is walked"
        );
        assert!(
            !bus.state_reads.contains(&obj(":1.5", "/secret")) && !bus.info_reads.contains(&obj(":1.5", "/hidden")),
            "hidden subtrees are skipped, and a hidden node is asked for its states only"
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
        // A reused pid (other start time) reads nothing at all.
        let mut bus = FakeBus::fixture();
        let reused = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let (roots, listed) = read_tree(&mut bus, reused, &probe, [0.0, 0.0, 10.0, 10.0], [10, 10]).unwrap();
        assert!(roots.is_empty() && listed.is_empty() && bus.state_reads.is_empty());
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

    const TARGET: TargetBinding = TargetBinding { pid: 10, start_time: 7 };

    fn walk(bus: &mut FakeBus) -> Result<Vec<String>, String> {
        let probe = Alive(HashMap::from([(10, 7)]));
        let region = [0.0, 0.0, 1000.0, 1000.0];
        let (_, listed) = read_tree(bus, TARGET, &probe, region, [1000, 1000])?;
        Ok(listed.into_iter().filter_map(|l| l.title).collect())
    }

    /// `rows` rows in the fixture's window, each with a button in it.
    fn long_list(rows: usize) -> FakeBus {
        let mut bus = FakeBus::fixture();
        for i in 0..rows {
            let (row, cell) = (format!("/row{i}"), format!("/row{i}/b"));
            let button = obj(":1.5", &cell);
            bus.add(
                button.clone(),
                "push button",
                43,
                &format!("b{i}"),
                [0, 0, 9, 9],
                vec![],
                None,
            );
            bus.add(
                obj(":1.5", &row),
                "list item",
                32,
                &format!("r{i}"),
                [0, 0, 9, 9],
                vec![button],
                None,
            );
        }
        let rows = (0..rows).map(|i| obj(":1.5", &format!("/row{i}")));
        bus.nodes.get_mut(&obj(":1.5", "/w")).unwrap().1 = rows.collect();
        bus
    }

    #[test]
    fn nodes_read_together_keep_the_reading_order() {
        // More rows than one batch: each row is still followed by its button.
        let rows = BATCH + 10;
        let names = walk(&mut long_list(rows)).unwrap();
        let expected = (0..rows).flat_map(|i| [format!("r{i}"), format!("b{i}")]);
        assert_eq!(names[2..], expected.collect::<Vec<_>>());
    }

    #[test]
    fn a_tree_over_the_limit_loses_its_end_and_not_its_depth() {
        let mut bus = long_list(MAX_NODES * 2);
        let names = walk(&mut bus).unwrap();
        assert_eq!(bus.state_reads.len(), MAX_NODES, "never more, however many there are");
        assert_eq!(
            names[2..6],
            ["r0", "b0", "r1", "b1"],
            "the first rows with what is in them"
        );
        let buttons = names.iter().filter(|n| n.starts_with('b')).count();
        assert!(buttons > MAX_NODES / 3, "{buttons} buttons read");
    }

    #[test]
    fn a_node_that_closes_while_it_is_read_is_left_out() {
        let mut bus = FakeBus::fixture();
        bus.closes = Some(obj(":1.5", "/name"));
        let names = walk(&mut bus).unwrap();
        assert_eq!(names, ["gtk_fixture", "Freefall Fixture", "Go", "Plug"]);
        // The whole app closed: nothing, and no error.
        let mut bus = FakeBus::fixture();
        bus.closes = Some(obj(":1.5", "/org/a11y/atspi/accessible/root"));
        assert_eq!(walk(&mut bus), Ok(vec![]));
        let mut bus = FakeBus::fixture();
        bus.pids.remove(":1.5");
        bus.pids.remove(":1.7");
        assert_eq!(walk(&mut bus), Ok(vec![]), "never there");
    }

    #[test]
    fn an_app_that_goes_silent_is_an_error_and_not_a_shorter_list() {
        for answers in 0..6 {
            let mut bus = FakeBus::fixture();
            bus.answers = Some(answers);
            let read = walk(&mut bus);
            assert_eq!(read, Err("at-spi: the app does not answer".into()), "after {answers}");
        }
    }

    #[test]
    fn a_tree_that_contains_itself_ends() {
        let mut bus = FakeBus::fixture();
        bus.nodes.get_mut(&obj(":1.5", "/go")).unwrap().1 = vec![obj(":1.5", "/w"), obj(":1.5", "/go")];
        assert!(!walk(&mut bus).unwrap().is_empty());
        assert!(bus.state_reads.len() <= MAX_NODES);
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
}
